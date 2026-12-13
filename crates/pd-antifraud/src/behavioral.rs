//! Behavioral AntiFraud detectors operating directly on segmented `.pddb` storage:
//!
//! 1. `coseat` (`detect_coseat`): Shared-table frequency graph vs random-seating expectation
//!    stratified by `(room, format, bb_units)` + connected components + evidence hands.
//! 2. `account_change` (`detect_account_changes`): Temporal non-overlap (or bounded transition
//!    window) combined with 6-component behavioral similarity.
//! 3. `chipdump` / `softplay` (`detect_chipdump_softplay`): Head-to-head net & All-in EV
//!    transfer anomaly Z-scores + softplay aggression/fold/checkdown deviation vs field baseline.
//!
//! Strictly NO medians and NO automated "bot" / "colluder" verdict labels — evidence & metrics only.

use crate::error::{AntiFraudError, Result};
use crate::similarity::{
    compare_players, extract_fingerprints_batch, PlayerFingerprint, SimilarityConfig,
};
use crate::stats_math::{antifraud_pool, normal_p_two_sided, HonestSummary};
use pd_model::{pf_flags, ActionKind, EventV2Rec, HandRec, PlayerHandRec, Room, Street};
use pd_stats::decisions_sidecar::{
    CompactLineToken, DecHotHeader, DecLinesHeader, DecNumHeader, HandLineMeta, HandNumMeta,
    HotDecLineRec, HotDecNumRec, HotDecRec, SeatFinRec, SeatHotRec, SeatNumRec,
    DECISIONS_HOT_FILENAME, DECISIONS_LINES_FILENAME, DECISIONS_NUM_FILENAME, DEC_HOT_MAGIC,
    DEC_LINES_MAGIC, DEC_NUM_MAGIC, DEC_SIDECAR_VERSION, SEAT_FLAG_NEEDS_FULL_REPLAY,
    SIDECAR_HDR_MIXED_UPLOADS,
};
use pd_stats::{QueryFilter, Subject};
use pd_storage::{Database, Mmap, SegmentReader};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;

/// Bit positions matching `pd_stats::decisions_sidecar::HotDecLineRec.bool_flags`.
pub(crate) const DBOOL_IS_IP_ALL: u32 = 1 << 9;
pub(crate) const DBOOL_IS_OOP_ALL: u32 = 1 << 10;
pub(crate) const DBOOL_STRICT_ALLIN: u32 = 1 << 13;
pub(crate) const DBOOL_EFF_ALLIN: u32 = 1 << 15;

/// Alignment- and bounds-checked Pod header read for validated `decisions_*.bin` mmaps.
#[inline]
fn read_pod_unaligned<T: Copy>(bytes: &[u8]) -> Option<T> {
    if bytes.len() < std::mem::size_of::<T>() {
        return None;
    }
    // SAFETY: `T` is a `#[repr(C)]` `bytemuck::Pod` struct from `pd_stats::decisions_sidecar`,
    // and `bytes.len() >= size_of::<T>()`.
    Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<T>()) })
}

/// Alignment- and length-checked zero-copy slice cast for `#[repr(C)]` `Pod` records inside
/// validated page-aligned `decisions_*.bin` mmaps.
#[inline]
fn try_cast_pod_slice<T: Copy>(bytes: &[u8]) -> Option<&[T]> {
    let sz = std::mem::size_of::<T>();
    let align = std::mem::align_of::<T>();
    if sz == 0 || bytes.len() % sz != 0 || (bytes.as_ptr() as usize) % align != 0 {
        return None;
    }
    // SAFETY: `T` is `#[repr(C)]` `Pod` (valid for all bit patterns), `bytes` is properly aligned
    // for `T`, and `bytes.len()` is an exact multiple of `size_of::<T>()`.
    Some(unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<T>(), bytes.len() / sz) })
}

/// Read-only zero-copy mmap handle over `decisions_hot.bin` (+ optional `decisions_lines.bin`
/// and `decisions_num.bin`), sharing `SegmentReader`'s cached mmaps and re-validating every
/// header, alignment, and byte bound outside the cache callback.
pub(crate) struct AntifraudSidecarView {
    hot_mmap: Arc<Mmap>,
    lines_mmap: Option<Arc<Mmap>>,
    num_mmap: Option<Arc<Mmap>>,
    header: DecHotHeader,
    lines_header: Option<DecLinesHeader>,
}

impl AntifraudSidecarView {
    fn validate_hot_bytes(
        mmap: &[u8],
        seg_hdr: &pd_model::SegmentHeader,
    ) -> Option<DecHotHeader> {
        let hdr: DecHotHeader = read_pod_unaligned(mmap)?;
        if hdr.magic != DEC_HOT_MAGIC
            || hdr.version != DEC_SIDECAR_VERSION
            || hdr.segment_id != seg_hdr.segment_id
            || hdr.n_hands != seg_hdr.n_hands
            || hdr.n_events != seg_hdr.n_events
            || hdr.n_seats != seg_hdr.n_player_hands
        {
            return None;
        }
        if (hdr.seats_hot_offset & 7) != 0
            || (hdr.seats_fin_offset & 7) != 0
            || (hdr.decs_hot_offset & 7) != 0
        {
            return None;
        }
        let n_hands = usize::try_from(hdr.n_hands).ok()?;
        let n_seats = usize::try_from(hdr.n_seats).ok()?;
        let n_decs = usize::try_from(hdr.n_decisions).ok()?;
        let seats_hot_off = usize::try_from(hdr.seats_hot_offset).ok()?;
        let seats_fin_off = usize::try_from(hdr.seats_fin_offset).ok()?;
        let decs_hot_off = usize::try_from(hdr.decs_hot_offset).ok()?;
        let offsets_start = std::mem::size_of::<DecHotHeader>();
        let offsets_end = n_hands
            .checked_add(1)?
            .checked_mul(std::mem::size_of::<u32>())?
            .checked_add(offsets_start)?;
        let seats_hot_end = n_seats
            .checked_mul(std::mem::size_of::<SeatHotRec>())?
            .checked_add(seats_hot_off)?;
        let seats_fin_end = n_seats
            .checked_mul(std::mem::size_of::<SeatFinRec>())?
            .checked_add(seats_fin_off)?;
        let decs_hot_end = n_decs
            .checked_mul(std::mem::size_of::<HotDecRec>())?
            .checked_add(decs_hot_off)?;
        if offsets_end > seats_hot_off
            || seats_hot_end > seats_fin_off
            || seats_fin_end > decs_hot_off
            || decs_hot_end > mmap.len()
        {
            return None;
        }
        let offsets = try_cast_pod_slice::<u32>(&mmap[offsets_start..offsets_end])?;
        try_cast_pod_slice::<SeatHotRec>(&mmap[seats_hot_off..seats_hot_end])?;
        try_cast_pod_slice::<SeatFinRec>(&mmap[seats_fin_off..seats_fin_end])?;
        try_cast_pod_slice::<HotDecRec>(&mmap[decs_hot_off..decs_hot_end])?;
        if offsets.first().copied() != Some(0)
            || offsets.last().copied().map(u64::from) != Some(hdr.n_seats)
        {
            return None;
        }
        Some(hdr)
    }

    fn validate_lines_bytes(
        mmap: &[u8],
        seg_hdr: &pd_model::SegmentHeader,
        hot_hdr: &DecHotHeader,
        n_hands: usize,
        n_decs: usize,
    ) -> Option<DecLinesHeader> {
        let lh: DecLinesHeader = read_pod_unaligned(mmap)?;
        if lh.magic != DEC_LINES_MAGIC
            || lh.version != DEC_SIDECAR_VERSION
            || lh.segment_id != seg_hdr.segment_id
            || lh.n_hands != hot_hdr.n_hands
            || lh.n_events != hot_hdr.n_events
            || lh.n_seats != hot_hdr.n_seats
            || lh.n_decisions != hot_hdr.n_decisions
        {
            return None;
        }
        let n_tok = usize::try_from(lh.n_tokens).ok()?;
        let n_bs = usize::try_from(lh.n_bet_sizes).ok()?;
        let hm_start = std::mem::size_of::<DecLinesHeader>();
        let bs_start = hm_start.checked_add(n_hands.checked_mul(std::mem::size_of::<HandLineMeta>())?)?;
        let tok_start = bs_start.checked_add(n_bs.checked_mul(std::mem::size_of::<f64>())?)?;
        let dl_start = tok_start.checked_add(n_tok.checked_mul(std::mem::size_of::<CompactLineToken>())?)?;
        let expected = dl_start.checked_add(n_decs.checked_mul(std::mem::size_of::<HotDecLineRec>())?)?;
        if mmap.len() < expected {
            return None;
        }
        try_cast_pod_slice::<HandLineMeta>(&mmap[hm_start..bs_start])?;
        try_cast_pod_slice::<f64>(&mmap[bs_start..tok_start])?;
        try_cast_pod_slice::<CompactLineToken>(&mmap[tok_start..dl_start])?;
        try_cast_pod_slice::<HotDecLineRec>(&mmap[dl_start..expected])?;
        Some(lh)
    }

    fn validate_num_bytes(
        mmap: &[u8],
        seg_hdr: &pd_model::SegmentHeader,
        hot_hdr: &DecHotHeader,
        n_hands: usize,
        n_seats: usize,
        n_decs: usize,
    ) -> bool {
        let Some(nh) = read_pod_unaligned::<DecNumHeader>(mmap) else {
            return false;
        };
        if nh.magic != DEC_NUM_MAGIC
            || nh.version != DEC_SIDECAR_VERSION
            || nh.segment_id != seg_hdr.segment_id
            || nh.n_hands != hot_hdr.n_hands
            || nh.n_events != hot_hdr.n_events
            || nh.n_seats != hot_hdr.n_seats
            || nh.n_decisions != hot_hdr.n_decisions
        {
            return false;
        }
        let Some(sn_start) = std::mem::size_of::<DecNumHeader>()
            .checked_add(n_hands.checked_mul(std::mem::size_of::<HandNumMeta>()).unwrap_or(usize::MAX))
        else {
            return false;
        };
        let Some(dn_start) = sn_start
            .checked_add(n_seats.checked_mul(std::mem::size_of::<SeatNumRec>()).unwrap_or(usize::MAX))
        else {
            return false;
        };
        let Some(expected) = dn_start
            .checked_add(n_decs.checked_mul(std::mem::size_of::<HotDecNumRec>()).unwrap_or(usize::MAX))
        else {
            return false;
        };
        if mmap.len() < expected {
            return false;
        }
        try_cast_pod_slice::<HotDecNumRec>(&mmap[dn_start..expected]).is_some()
    }

    pub(crate) fn open(seg: &SegmentReader, need_lines: bool, need_num: bool) -> Option<Self> {
        let seg_hdr = seg.header();
        let hot_mmap = seg.get_or_open_cached_mmap(DECISIONS_HOT_FILENAME, |m| {
            Self::validate_hot_bytes(m, seg_hdr).is_some()
        })?;
        let hdr = Self::validate_hot_bytes(&hot_mmap, seg_hdr)?;
        let n_hands = usize::try_from(hdr.n_hands).ok()?;
        let n_seats = usize::try_from(hdr.n_seats).ok()?;
        let n_decs = usize::try_from(hdr.n_decisions).ok()?;

        let mut lines_mmap = None;
        let mut lines_header = None;
        if need_lines {
            let lm = seg.get_or_open_cached_mmap(DECISIONS_LINES_FILENAME, |m| {
                Self::validate_lines_bytes(m, seg_hdr, &hdr, n_hands, n_decs).is_some()
            })?;
            let lh = Self::validate_lines_bytes(&lm, seg_hdr, &hdr, n_hands, n_decs)?;
            lines_mmap = Some(lm);
            lines_header = Some(lh);
        }

        let mut num_mmap = None;
        if need_num {
            let nm = seg.get_or_open_cached_mmap(DECISIONS_NUM_FILENAME, |m| {
                Self::validate_num_bytes(m, seg_hdr, &hdr, n_hands, n_seats, n_decs)
            })?;
            if !Self::validate_num_bytes(&nm, seg_hdr, &hdr, n_hands, n_seats, n_decs) {
                return None;
            }
            num_mmap = Some(nm);
        }

        Some(Self {
            hot_mmap,
            lines_mmap,
            num_mmap,
            header: hdr,
            lines_header,
        })
    }

    #[inline]
    pub(crate) fn has_mixed_uploads(&self) -> bool {
        (self.header.flags & SIDECAR_HDR_MIXED_UPLOADS) != 0
    }

    #[inline]
    pub(crate) fn hand_seat_offsets(&self) -> &[u32] {
        let start = std::mem::size_of::<DecHotHeader>();
        let len = (self.header.n_hands as usize + 1) * std::mem::size_of::<u32>();
        try_cast_pod_slice(&self.hot_mmap[start..start + len]).unwrap_or(&[])
    }

    #[inline]
    pub(crate) fn seats_hot(&self) -> &[SeatHotRec] {
        let start = self.header.seats_hot_offset as usize;
        let len = (self.header.n_seats as usize) * std::mem::size_of::<SeatHotRec>();
        try_cast_pod_slice(&self.hot_mmap[start..start + len]).unwrap_or(&[])
    }

    #[inline]
    pub(crate) fn seats_fin(&self) -> &[SeatFinRec] {
        let start = self.header.seats_fin_offset as usize;
        let len = (self.header.n_seats as usize) * std::mem::size_of::<SeatFinRec>();
        try_cast_pod_slice(&self.hot_mmap[start..start + len]).unwrap_or(&[])
    }

    #[inline]
    pub(crate) fn decs_hot(&self) -> &[HotDecRec] {
        let start = self.header.decs_hot_offset as usize;
        let len = (self.header.n_decisions as usize) * std::mem::size_of::<HotDecRec>();
        try_cast_pod_slice(&self.hot_mmap[start..start + len]).unwrap_or(&[])
    }

    #[inline]
    pub(crate) fn hands_line_meta(&self) -> Option<&[HandLineMeta]> {
        let lm = self.lines_mmap.as_ref()?;
        let start = std::mem::size_of::<DecLinesHeader>();
        let len = (self.header.n_hands as usize) * std::mem::size_of::<HandLineMeta>();
        try_cast_pod_slice(&lm[start..start + len])
    }

    #[inline]
    pub(crate) fn bet_sizes(&self) -> Option<&[f64]> {
        let lm = self.lines_mmap.as_ref()?;
        let lh = self.lines_header.as_ref()?;
        let start = std::mem::size_of::<DecLinesHeader>()
            + (self.header.n_hands as usize) * std::mem::size_of::<HandLineMeta>();
        let len = (lh.n_bet_sizes as usize) * std::mem::size_of::<f64>();
        try_cast_pod_slice(&lm[start..start + len])
    }

    #[inline]
    pub(crate) fn line_tokens(&self) -> Option<&[CompactLineToken]> {
        let lm = self.lines_mmap.as_ref()?;
        let lh = self.lines_header.as_ref()?;
        let start = std::mem::size_of::<DecLinesHeader>()
            + (self.header.n_hands as usize) * std::mem::size_of::<HandLineMeta>()
            + (lh.n_bet_sizes as usize) * std::mem::size_of::<f64>();
        let len = (lh.n_tokens as usize) * std::mem::size_of::<CompactLineToken>();
        try_cast_pod_slice(&lm[start..start + len])
    }

    #[inline]
    pub(crate) fn decs_lines(&self) -> Option<&[HotDecLineRec]> {
        let lm = self.lines_mmap.as_ref()?;
        let lh = self.lines_header.as_ref()?;
        let start = std::mem::size_of::<DecLinesHeader>()
            + (self.header.n_hands as usize) * std::mem::size_of::<HandLineMeta>()
            + (lh.n_bet_sizes as usize) * std::mem::size_of::<f64>()
            + (lh.n_tokens as usize) * std::mem::size_of::<CompactLineToken>();
        let len = (self.header.n_decisions as usize) * std::mem::size_of::<HotDecLineRec>();
        try_cast_pod_slice(&lm[start..start + len])
    }

    #[inline]
    pub(crate) fn decs_num(&self) -> Option<&[HotDecNumRec]> {
        let nm = self.num_mmap.as_ref()?;
        let start = std::mem::size_of::<DecNumHeader>()
            + (self.header.n_hands as usize) * std::mem::size_of::<HandNumMeta>()
            + (self.header.n_seats as usize) * std::mem::size_of::<SeatNumRec>();
        let len = (self.header.n_decisions as usize) * std::mem::size_of::<HotDecNumRec>();
        try_cast_pod_slice(&nm[start..start + len])
    }

    #[inline]
    pub(crate) fn find_seat(&self, h_idx: usize, seat_idx: u8) -> Option<usize> {
        let offsets = self.hand_seat_offsets();
        let s_start = *offsets.get(h_idx)? as usize;
        let s_end = *offsets.get(h_idx + 1)? as usize;
        let seats = self.seats_hot();
        if s_end > seats.len() {
            return None;
        }
        for s in s_start..s_end {
            if seats[s].seat_idx == seat_idx {
                return Some(s);
            }
        }
        None
    }

    /// Reconstruct a minimal non-card `PlayerHandRec` for `matches_hand` / `identify_h2h_pair`
    /// without touching `player_hands.zst`.
    #[inline]
    pub(crate) fn make_player_rec(
        seat: &SeatHotRec,
        fin: &SeatFinRec,
        hand: &HandRec,
    ) -> PlayerHandRec {
        PlayerHandRec {
            player_id: seat.player_id,
            hand_uid: hand.hand_uid,
            hand_local_idx: seat.hand_local_idx,
            upload_id: hand.upload_id,
            starting_stack: fin.starting_stack,
            bounty_units: 0,
            net_units: fin.net_units,
            ev_net_units: fin.ev_net_units,
            rake_units: 0,
            splash_units: 0,
            preflop_flags: seat.preflop_flags,
            seat_idx: seat.seat_idx,
            seat_no: 0,
            position: seat.position,
            hole_len: seat.hole_len,
            hole_cards: [0; 6],
            flop_hand_class: 0,
            turn_hand_class: 0,
            river_hand_class: 0,
            _pad: [0; 3],
        }
    }

    /// O(1) zero-Zstd equivalent of `count_postflop_events(ev_slice)` from `decisions_hot.bin`.
    /// Returns `None` if any seat of `h_idx` requires full event replay.
    #[inline]
    pub(crate) fn count_postflop_events_for_hand(
        &self,
        h_idx: usize,
    ) -> Option<(bool, [u64; 16], [u64; 16])> {
        let offsets = self.hand_seat_offsets();
        let s_start = *offsets.get(h_idx)? as usize;
        let s_end = *offsets.get(h_idx + 1)? as usize;
        let seats = self.seats_hot();
        let decs = self.decs_hot();
        if s_end > seats.len() {
            return None;
        }
        let mut post_bet_or_raise_seen = false;
        let mut seat_post_aggr = [0u64; 16];
        let mut seat_post_decs = [0u64; 16];
        for seat in &seats[s_start..s_end] {
            if (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) != 0 {
                return None;
            }
            let s = seat.seat_idx as usize;
            if s >= 16 || seat.dec_count == 0 {
                continue;
            }
            let d_start = seat.dec_start as usize;
            let d_end = d_start.saturating_add(seat.dec_count as usize);
            if d_end > decs.len() {
                return None;
            }
            for dec in &decs[d_start..d_end] {
                if (1..=3).contains(&dec.street_u8()) {
                    seat_post_decs[s] += 1;
                    if matches!(
                        dec.action(),
                        ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn
                    ) {
                        seat_post_aggr[s] += 1;
                        post_bet_or_raise_seen = true;
                    }
                }
            }
        }
        Some((post_bet_or_raise_seen, seat_post_aggr, seat_post_decs))
    }

    /// Reconstruct all seated `PlayerHandRec`s of `h_idx` directly from `decisions_hot.bin`
    /// sorted by `seat_idx` (valid when `!has_tombstones || !self.has_mixed_uploads()`).
    #[inline]
    pub(crate) fn fill_hand_seats(
        &self,
        hand: &HandRec,
        h_idx: usize,
        out: &mut Vec<PlayerHandRec>,
    ) -> bool {
        out.clear();
        let offsets = self.hand_seat_offsets();
        let (Some(&s_start_u), Some(&s_end_u)) = (offsets.get(h_idx), offsets.get(h_idx + 1)) else {
            return false;
        };
        let s_start = s_start_u as usize;
        let s_end = s_end_u as usize;
        let seats = self.seats_hot();
        let fins = self.seats_fin();
        if s_end > seats.len() || s_end > fins.len() {
            return false;
        }
        for i in s_start..s_end {
            out.push(Self::make_player_rec(&seats[i], &fins[i], hand));
        }
        if out.len() > 1 {
            out.sort_unstable_by_key(|r| r.seat_idx);
        }
        true
    }
}

/// Reusable sparse-to-dense event block reader delegating to WS1 `pd_storage::EventSuperchunkCursor`
/// (checked offset math, 64-block v2/v3 superchunk caching, reusable scratch buffers, clean cancellation).
pub(crate) struct EventSuperchunkCursor<'a> {
    inner: pd_storage::EventSuperchunkCursor<'a>,
    cancel_flag: AtomicBool,
}

impl<'a> EventSuperchunkCursor<'a> {
    #[inline]
    pub(crate) fn new(seg: &'a SegmentReader) -> Self {
        Self {
            inner: pd_storage::EventSuperchunkCursor::new(seg),
            cancel_flag: AtomicBool::new(false),
        }
    }

    pub(crate) fn read_for_hand(
        &mut self,
        hand: &HandRec,
        hand_local_idx: u32,
        remaining_after: usize,
        last_b_idx: usize,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<&[EventV2Rec]> {
        if hand.event_count == 0 {
            return Ok(&[]);
        }
        let seg = self.inner.segment();
        if !seg.is_v2() {
            return Ok(seg.hand_events(hand));
        }
        if is_cancelled() {
            self.cancel_flag.store(true, Ordering::Relaxed);
            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
        }
        let bounded_last = if remaining_after >= 4 {
            last_b_idx
        } else {
            seg.event_block_for_hand_idx(hand_local_idx)
        };
        match self
            .inner
            .hand_events_bounded(hand_local_idx, bounded_last, Some(&self.cancel_flag))
        {
            Ok(slice) => Ok(slice),
            Err(pd_storage::StorageError::Cancelled) => {
                Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled))
            }
            Err(e) => Err(AntiFraudError::Storage(e)),
        }
    }
}

/// Multi-member CSR read with mid-segment cooperative cancellation polling.
pub(crate) fn read_multi_player_hands_polled<F>(
    seg: &SegmentReader,
    members: &[(u64, Option<i64>, Option<i64>)],
    req_pf_flags: u64,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    accept: F,
) -> Result<Vec<PlayerHandRec>>
where
    F: Fn(&PlayerHandRec, Option<i64>, Option<i64>) -> bool + Sync,
{
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    let cancel_flag = AtomicBool::new(false);
    let poll_cnt = AtomicUsize::new(0);
    let res = seg.read_multi_player_hands_ephemeral_cancellable(
        members,
        req_pf_flags,
        false,
        Some(&cancel_flag),
        |rec, min_ts, max_ts| {
            if (poll_cnt.fetch_add(1, Ordering::Relaxed) & 0xFF) == 0 && is_cancelled() {
                cancel_flag.store(true, Ordering::Relaxed);
                return false;
            }
            if cancel_flag.load(Ordering::Relaxed) {
                return false;
            }
            accept(rec, min_ts, max_ts)
        },
    );
    if cancel_flag.load(Ordering::Relaxed) || matches!(res, Err(pd_storage::StorageError::Cancelled))
    {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    Ok(res?)
}

/// Maintain up to `max_ev` `(hand_local_idx, hand_uid)` pairs with the smallest `hand_local_idx`.
/// O(1) in the common monotonic-ascending case; exact parity with ascending hand-index scans.
#[inline]
fn push_smallest_evidence(
    slot: &mut (u32, Vec<(u32, u64)>),
    max_ev: usize,
    h_idx: u32,
    uid: u64,
) {
    if max_ev == 0 {
        return;
    }
    if slot.1.len() < max_ev {
        slot.1.push((h_idx, uid));
        if h_idx > slot.0 {
            slot.0 = h_idx;
        }
    } else if h_idx < slot.0 {
        if let Some((pos, _)) = slot.1.iter().enumerate().max_by_key(|(_, x)| x.0) {
            slot.1[pos] = (h_idx, uid);
            slot.0 = slot.1.iter().map(|x| x.0).max().unwrap_or(0);
        }
    }
}

#[inline]
fn ordered_pair(a: u64, b: u64) -> (u64, u64) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

fn resolve_name(db: &Database, pid: u64) -> String {
    db.player_name(pid)
        .map(|(_, n)| n.to_string())
        .unwrap_or_else(|| format!("player_{pid}"))
}

/// Ephemeral zero-OnceLock collector for up to `limit` live `hand_uid`s belonging to `player_id`.
/// Decompresses zero event blocks and leaves zero permanent cache RAM behind.
#[allow(dead_code)]
pub(crate) fn collect_player_sample_uids_ephemeral(
    db: &Database,
    player_id: u64,
    limit: usize,
) -> Vec<u64> {
    if limit == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(limit);
    for seg in db.segments() {
        let hdr = seg.header();
        if hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
            continue;
        }
        if seg.player_csr_entry(player_id).is_none() {
            continue;
        }
        let Ok(recs) = seg.read_player_hands_ephemeral(player_id) else {
            continue;
        };
        let hands = seg.hands();
        for rec in recs {
            if db.is_upload_tombstoned(rec.upload_id) {
                continue;
            }
            if let Some(h) = hands.get(rec.hand_local_idx as usize) {
                if !db.is_upload_tombstoned(h.upload_id) {
                    out.push(h.hand_uid);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }
    out
}

/// Batched ephemeral collector for up to `limit` live `hand_uid`s for each player in `player_ids`.
/// Produces 100% identical UID lists and ordering to calling `collect_player_sample_uids_ephemeral`
/// per player, while scanning each segment at most once and stopping early once all players fill.
pub(crate) fn collect_player_sample_uids_batch_ephemeral(
    db: &Database,
    player_ids: &[u64],
    limit: usize,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<HashMap<u64, Vec<u64>>> {
    let mut out: HashMap<u64, Vec<u64>> = HashMap::with_capacity(player_ids.len());
    if limit == 0 || player_ids.is_empty() {
        return Ok(out);
    }
    let mut remaining: HashSet<u64> = HashSet::with_capacity(player_ids.len());
    for &pid in player_ids {
        remaining.insert(pid);
        out.entry(pid).or_insert_with(|| Vec::with_capacity(limit));
    }
    let cancel_flag = AtomicBool::new(false);
    let mut ph_blk_buf: Vec<PlayerHandRec> = Vec::new();
    let mut ph_comp_buf: Vec<u8> = Vec::new();
    let mut members_buf: Vec<(u64, Option<i64>, Option<i64>)> = Vec::new();

    for seg in db.segments() {
        if remaining.is_empty() {
            break;
        }
        if is_cancelled() {
            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
        }
        let hdr = seg.header();
        if hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
            continue;
        }
        let hands = seg.hands();
        if hands.is_empty() {
            continue;
        }

        if remaining.len() <= 32 {
            members_buf.clear();
            for &pid in &remaining {
                if seg.player_csr_entry(pid).is_some() {
                    members_buf.push((pid, None, None));
                }
            }
            if members_buf.is_empty() {
                continue;
            }
            members_buf.sort_unstable_by_key(|m| m.0);
            let recs = match read_multi_player_hands_polled(
                seg,
                &members_buf,
                0,
                is_cancelled,
                |rec, _, _| {
                    if db.is_upload_tombstoned(rec.upload_id) {
                        return false;
                    }
                    hands
                        .get(rec.hand_local_idx as usize)
                        .is_some_and(|h| !db.is_upload_tombstoned(h.upload_id))
                },
            ) {
                Ok(r) => r,
                Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled)) => {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                Err(_) => continue,
            };
            for rec in recs {
                if !remaining.contains(&rec.player_id) {
                    continue;
                }
                if let Some(h) = hands.get(rec.hand_local_idx as usize) {
                    if let Some(v) = out.get_mut(&rec.player_id) {
                        if v.len() < limit {
                            v.push(h.hand_uid);
                            if v.len() >= limit {
                                remaining.remove(&rec.player_id);
                            }
                        }
                    }
                }
            }
        } else {
            let mut cancelled = false;
            let res = seg.for_each_player_block_bulk_cancellable(
                Some(&cancel_flag),
                &mut ph_blk_buf,
                &mut ph_comp_buf,
                |blk| {
                    if cancelled || remaining.is_empty() {
                        return;
                    }
                    if is_cancelled() {
                        cancel_flag.store(true, Ordering::Relaxed);
                        cancelled = true;
                        return;
                    }
                    for rec in blk {
                        if !remaining.contains(&rec.player_id) {
                            continue;
                        }
                        if db.is_upload_tombstoned(rec.upload_id) {
                            continue;
                        }
                        if let Some(h) = hands.get(rec.hand_local_idx as usize) {
                            if !db.is_upload_tombstoned(h.upload_id) {
                                if let Some(v) = out.get_mut(&rec.player_id) {
                                    if v.len() < limit {
                                        v.push(h.hand_uid);
                                        if v.len() >= limit {
                                            remaining.remove(&rec.player_id);
                                            if remaining.is_empty() {
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                },
            );
            if cancelled || matches!(res, Err(pd_storage::StorageError::Cancelled)) {
                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
            }
        }
    }
    Ok(out)
}

/// Fallback grouping of `all_ph` by `hand_local_idx` when a legacy segment lacks `hand_players.idx`.
fn build_hand_groups_fallback(n_hands: usize, all_ph: &[PlayerHandRec]) -> Vec<Vec<u32>> {
    let mut groups: Vec<Vec<u32>> = vec![Vec::new(); n_hands];
    for (pos, rec) in all_ph.iter().enumerate() {
        let h_idx = rec.hand_local_idx as usize;
        if h_idx < n_hands {
            groups[h_idx].push(pos as u32);
        }
    }
    for g in &mut groups {
        if g.len() > 1 {
            g.sort_unstable_by_key(|&p| all_ph[p as usize].seat_idx);
        }
    }
    groups
}

// ============================================================================
// 1. Co-Seat Detector (Shared-Table Frequency vs Random Expectation)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CoseatConfig {
    /// Minimum shared hands for a pair to be reported (default 15).
    pub min_shared_hands: u64,
    /// Minimum observed/expected ratio `O / E` (default 2.0).
    pub min_ratio: f64,
    /// Restrict strictly to HU hands (`n_players == 2`) if true; default false (all table sizes).
    pub hu_only: bool,
    /// Maximum evidence hand UIDs stored per edge (default 20).
    pub max_evidence_hands: usize,
    /// Optional focus set of player IDs: when `Some`, computes exact co-seating and random-seating
    /// expectation strictly for pairs among `focus_player_ids` in O(focus hands) without scanning
    /// every player in the database (or narrows `target_player_id` candidates when both are set).
    #[serde(default)]
    pub focus_player_ids: Option<Vec<u64>>,
    /// Optional 1-vs-DB target player ID: uses 2-pass CSR scanning (all hands of `target_player_id`,
    /// then full DB strata only for qualifying opponents) to compare 1 player against the whole DB.
    #[serde(default)]
    pub target_player_id: Option<u64>,
    #[serde(default)]
    pub query: QueryFilter,
}

impl Default for CoseatConfig {
    fn default() -> Self {
        Self {
            min_shared_hands: 15,
            min_ratio: 2.0,
            hu_only: false,
            max_evidence_hands: 20,
            focus_player_ids: None,
            target_player_id: None,
            query: QueryFilter::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoseatEdge {
    pub player_a_id: u64,
    pub player_a_name: String,
    pub player_b_id: u64,
    pub player_b_name: String,
    pub shared_hands: u64,
    pub expected_hands: f64,
    pub ratio_o_over_e: Option<f64>,
    pub hands_a: u64,
    pub hands_b: u64,
    /// `100 * shared_hands / hands_a`.
    pub share_of_a_pct: Option<f64>,
    /// `100 * shared_hands / hands_b`.
    pub share_of_b_pct: Option<f64>,
    pub evidence_hand_uids: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoseatComponent {
    pub member_ids: Vec<u64>,
    pub member_names: Vec<String>,
    pub edge_count: usize,
    pub total_shared_hands: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoseatReport {
    pub total_hands_scanned: u64,
    pub total_pairs_seen: usize,
    pub edges: Vec<CoseatEdge>,
    pub components: Vec<CoseatComponent>,
    pub ratio_summary: HonestSummary,
}

type Stratum = (u8, u8, i64);

const COSEAT_DENSE_MAX_PID: u64 = 2_000_000;
const COSEAT_FUSED_MAX_DENSE_CAP: usize = 300_000;
const COSEAT_FUSED_MAX_STRATA_BYTES_PER_THREAD: usize = 16 * 1024 * 1024;
const COSEAT_PASS1_ATOMIC_THRESHOLD_CAP: usize = 4_096;
const COSEAT_PASS2_DENSE_MAX_PID: u64 = 4_000_000;
const COSEAT_PASS2_FLAT_STRATA_MAX_CELLS: usize = 4_000_000;
const COSEAT_PASS2_ATOMIC_THRESHOLD_CELLS: usize = 1_048_576;
const COSEAT_HOT_CHUNK_HANDS: usize = 16_384;

/// Small linear-scan + 1-slot cached stratum table per segment (99%+ 1-slot hit rate, 0 SipHash).
#[derive(Default)]
struct LocalStrata {
    keys: Vec<Stratum>,
    hands: Vec<u64>,
    seat_slots: Vec<u64>,
    tid_hands: Vec<u64>,
    last_key: Option<Stratum>,
    last_idx: usize,
}

impl LocalStrata {
    #[inline]
    fn idx(&mut self, s: Stratum) -> usize {
        if self.last_key == Some(s) {
            return self.last_idx;
        }
        if let Some(pos) = self.keys.iter().position(|&k| k == s) {
            self.last_key = Some(s);
            self.last_idx = pos;
            return pos;
        }
        let pos = self.keys.len();
        self.keys.push(s);
        self.hands.push(0);
        self.seat_slots.push(0);
        self.tid_hands.push(0);
        self.last_key = Some(s);
        self.last_idx = pos;
        pos
    }

    fn flush_into(self, acc: &mut CoseatSegmentAcc, tid: Option<u64>) {
        let mut tid_tot = 0u64;
        for (i, st) in self.keys.into_iter().enumerate() {
            let h = self.hands[i];
            if h > 0 {
                *acc.stratum_hands.entry(st).or_insert(0) += h;
                *acc.stratum_seat_slots.entry(st).or_insert(0) += self.seat_slots[i];
            }
            if let Some(t) = tid {
                let th = self.tid_hands[i];
                if th > 0 {
                    tid_tot += th;
                    *acc.player_stratum.entry((t, st)).or_insert(0) += th;
                }
            }
        }
        if let Some(t) = tid {
            if tid_tot > 0 {
                *acc.player_totals.entry(t).or_insert(0) += tid_tot;
            }
        }
    }
}

#[derive(Default)]
struct CoseatSegmentAcc {
    total_hands: u64,
    stratum_hands: HashMap<Stratum, u64>,
    stratum_seat_slots: HashMap<Stratum, u64>,
    player_stratum: HashMap<(u64, Stratum), u64>,
    player_totals: HashMap<u64, u64>,
    pair_counts: HashMap<(u64, u64), u64>,
    pair_evidence: HashMap<(u64, u64), Vec<u64>>,
    /// Small local `opp_id -> shared_hands` counts when `dense_cap <= COSEAT_PASS1_ATOMIC_THRESHOLD_CAP`.
    target_dense_counts: Vec<u32>,
}

/// Detect pairs of players sharing tables significantly more often than random seating predicts.
/// Runs lock-free and parallel across segments with bounded ephemeral RAM (zero LRU thrash / OnceLock leak).
pub fn detect_coseat(db: &Database, cfg: &CoseatConfig) -> Result<CoseatReport> {
    detect_coseat_cancellable(db, cfg, &|| false)
}

/// Cancellable variant of [`detect_coseat`].
pub fn detect_coseat_cancellable(
    db: &Database,
    cfg: &CoseatConfig,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<CoseatReport> {
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    let compiled = cfg.query.compile(&Subject::AllPlayers);
    let has_player_filter = compiled.has_player_level_filters();

    let focus_ids: Option<Vec<u64>> = cfg.focus_player_ids.as_ref().map(|ids| {
        let mut v = ids.clone();
        v.sort_unstable();
        v.dedup();
        v
    });
    let target_id = cfg.target_player_id.filter(|&id| id != 0);
    if target_id.is_none() && focus_ids.as_ref().is_some_and(|v| v.len() < 2) {
        return Ok(CoseatReport {
            total_hands_scanned: 0,
            total_pairs_seen: 0,
            edges: Vec::new(),
            components: Vec::new(),
            ratio_summary: HonestSummary::default(),
        });
    }
    let focus_set: Option<HashSet<u64>> = focus_ids
        .as_ref()
        .map(|v| v.iter().copied().collect());

    let focus_members: Option<Vec<(u64, Option<i64>, Option<i64>)>> = focus_ids
        .as_ref()
        .map(|v| v.iter().map(|&pid| (pid, None, None)).collect());

    let has_tombstones = db.has_tombstoned_uploads();
    let candidate_segs: Vec<&SegmentReader> = db
        .segments()
        .iter()
        .filter(|seg| {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
                return false;
            }
            compiled.segment_may_match(hdr)
        })
        .collect();

    let defer_target_evidence = !has_player_filter && target_id.is_some();
    let max_possible_hands: u64 = candidate_segs.iter().map(|s| s.header().n_hands).sum();
    let dense_cap: usize = if defer_target_evidence && max_possible_hands < u32::MAX as u64 {
        let mp = db.max_player_id().unwrap_or(0);
        if mp > 0 && mp <= COSEAT_DENSE_MAX_PID {
            (mp as usize) + 1
        } else {
            0
        }
    } else {
        0
    };

    // Wave 4 Single-Pass Zero-Atomic Fused `hand_seats_hot` Path for 1-vs-DB dense target (`G06`):
    // Computes `pair_counts`, `player_totals` (ALL strata), AND `player_stratum` in ONE single
    // chunk-parallel `try_fold` pass over `hand_seats_hot` with ZERO atomics and ZERO Pass 2!
    let can_fused_single_pass = defer_target_evidence
        && focus_set.is_none()
        && dense_cap > 0
        && dense_cap <= COSEAT_FUSED_MAX_DENSE_CAP
        && !candidate_segs.is_empty()
        && candidate_segs.iter().all(|s| s.hand_seats_hot().is_some())
        && {
            let tid = target_id.unwrap();
            let tot_tid: u64 = candidate_segs
                .iter()
                .filter_map(|s| s.player_csr_entry(tid).map(|e| e.count as u64))
                .sum();
            tot_tid > 0 && tot_tid.saturating_mul(32) >= max_possible_hands
        };

    let mut total_hands = 0u64;
    let mut stratum_hands: HashMap<Stratum, u64> = HashMap::new();
    let mut stratum_seat_slots: HashMap<Stratum, u64> = HashMap::new();
    let mut player_stratum: HashMap<(u64, Stratum), u64> = HashMap::new();
    let mut player_totals: HashMap<u64, u64> = HashMap::new();
    let mut pair_counts: HashMap<(u64, u64), u64> = HashMap::new();
    let mut pair_evidence: HashMap<(u64, u64), Vec<u64>> = HashMap::new();
    let mut extra_nonqual_pairs_seen = 0usize;
    let mut fused_p2_done = false;

    if can_fused_single_pass {
        let tid = target_id.unwrap();
        let max_fused_strata = (COSEAT_FUSED_MAX_STRATA_BYTES_PER_THREAD / (dense_cap * 4)).max(1);
        let mut chunks: Vec<(usize, usize, usize)> = Vec::with_capacity(candidate_segs.len() * 4);
        for (seg_idx, seg) in candidate_segs.iter().enumerate() {
            let hands_len = seg.hands().len();
            let mut h_start = 0usize;
            while h_start < hands_len {
                let h_end = (h_start + COSEAT_HOT_CHUNK_HANDS).min(hands_len);
                chunks.push((seg_idx, h_start, h_end));
                h_start = h_end;
            }
        }

        struct FusedHotThreadAcc {
            dense_cap: usize,
            max_fused_strata: usize,
            total_hands: u64,
            strata_keys: Vec<Stratum>,
            strata_hands: Vec<u64>,
            strata_seat_slots: Vec<u64>,
            strata_tid_hands: Vec<u64>,
            last_st: Option<Stratum>,
            last_s_idx: usize,
            pair_counts: Vec<u32>,
            totals: Vec<u32>,
            strata_player_counts: Vec<Vec<u32>>,
            strata_overflowed: bool,
            overflow_pair_counts: HashMap<(u64, u64), u64>,
            overflow_totals: HashMap<u64, u64>,
            overflow_stratum: HashMap<(u64, Stratum), u64>,
        }
        impl FusedHotThreadAcc {
            fn new(dense_cap: usize, max_fused_strata: usize) -> Self {
                Self {
                    dense_cap,
                    max_fused_strata,
                    total_hands: 0,
                    strata_keys: Vec::new(),
                    strata_hands: Vec::new(),
                    strata_seat_slots: Vec::new(),
                    strata_tid_hands: Vec::new(),
                    last_st: None,
                    last_s_idx: 0,
                    pair_counts: vec![0u32; dense_cap],
                    totals: vec![0u32; dense_cap],
                    strata_player_counts: Vec::new(),
                    strata_overflowed: false,
                    overflow_pair_counts: HashMap::new(),
                    overflow_totals: HashMap::new(),
                    overflow_stratum: HashMap::new(),
                }
            }
            #[inline]
            fn stratum_idx(&mut self, st: Stratum) -> usize {
                if self.last_st == Some(st) {
                    return self.last_s_idx;
                }
                if let Some(pos) = self.strata_keys.iter().position(|&k| k == st) {
                    self.last_st = Some(st);
                    self.last_s_idx = pos;
                    return pos;
                }
                let pos = self.strata_keys.len();
                self.strata_keys.push(st);
                self.strata_hands.push(0);
                self.strata_seat_slots.push(0);
                self.strata_tid_hands.push(0);
                if !self.strata_overflowed {
                    if self.strata_player_counts.len() < self.max_fused_strata {
                        self.strata_player_counts.push(vec![0u32; self.dense_cap]);
                    } else {
                        self.strata_overflowed = true;
                        self.strata_player_counts.clear();
                    }
                }
                self.last_st = Some(st);
                self.last_s_idx = pos;
                pos
            }
            fn merge(mut self, other: Self) -> Self {
                self.total_hands += other.total_hands;
                for (d, s) in self.pair_counts.iter_mut().zip(other.pair_counts) {
                    *d = d.saturating_add(s);
                }
                for (d, s) in self.totals.iter_mut().zip(other.totals) {
                    *d = d.saturating_add(s);
                }
                for (k, v) in other.overflow_pair_counts {
                    *self.overflow_pair_counts.entry(k).or_insert(0) += v;
                }
                for (k, v) in other.overflow_totals {
                    *self.overflow_totals.entry(k).or_insert(0) += v;
                }
                for (k, v) in other.overflow_stratum {
                    *self.overflow_stratum.entry(k).or_insert(0) += v;
                }
                if other.strata_overflowed {
                    self.strata_overflowed = true;
                    self.strata_player_counts.clear();
                }
                let mut other_spc = other.strata_player_counts.into_iter();
                for (((st, h), slots), tid_h) in other
                    .strata_keys
                    .into_iter()
                    .zip(other.strata_hands.into_iter())
                    .zip(other.strata_seat_slots.into_iter())
                    .zip(other.strata_tid_hands.into_iter())
                {
                    let dst_idx = self.stratum_idx(st);
                    self.strata_hands[dst_idx] += h;
                    self.strata_seat_slots[dst_idx] += slots;
                    self.strata_tid_hands[dst_idx] += tid_h;
                    if let Some(src_vec) = other_spc.next() {
                        if !self.strata_overflowed {
                            for (d, s) in
                                self.strata_player_counts[dst_idx].iter_mut().zip(src_vec)
                            {
                                *d = d.saturating_add(s);
                            }
                        }
                    }
                }
                self
            }
        }

        let fused: FusedHotThreadAcc = antifraud_pool().install(|| {
            chunks
                .par_iter()
                .try_fold(
                    || FusedHotThreadAcc::new(dense_cap, max_fused_strata),
                    |mut acc, &(seg_idx, h_start, h_end)| -> Result<FusedHotThreadAcc> {
                        if is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        let seg = candidate_segs[seg_idx];
                        let hands = seg.hands();
                        let hot = seg.hand_seats_hot().unwrap();
                        let player_ids = hot.player_ids();
                        let upload_ids_col = hot.upload_ids_col();
                        let mut uniq_stack = [0u64; 16];
                        let mut uniq_overflow: Vec<u64> = Vec::new();

                        for h_idx in h_start..h_end {
                            if (h_idx & 1023) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            let hand = &hands[h_idx];
                            if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                                || hand.n_players < 2
                                || (cfg.hu_only && hand.n_players != 2)
                                || !compiled.matches_hand_header(hand)
                            {
                                continue;
                            }
                            acc.total_hands += 1;
                            let st: Stratum = (hand.room_id, hand.format, hand.bb_units);
                            let s_idx = acc.stratum_idx(st);
                            acc.strata_hands[s_idx] += 1;
                            acc.strata_seat_slots[s_idx] += hand.n_players as u64;

                            let range = hot.hand_seat_range(h_idx);
                            let pids = &player_ids[range.clone()];
                            let mut n_u = 0usize;
                            let mut has_tid = false;
                            uniq_overflow.clear();
                            for (off, &pid) in pids.iter().enumerate() {
                                if has_tombstones {
                                    if let Some(ucol) = upload_ids_col {
                                        if db.is_upload_tombstoned(ucol[range.start + off]) {
                                            continue;
                                        }
                                    }
                                }
                                if pid == tid {
                                    has_tid = true;
                                }
                                if n_u < 16 {
                                    if !uniq_stack[..n_u].contains(&pid) {
                                        uniq_stack[n_u] = pid;
                                        n_u += 1;
                                    }
                                } else {
                                    if uniq_overflow.is_empty() {
                                        uniq_overflow.extend_from_slice(&uniq_stack);
                                    }
                                    if !uniq_overflow.contains(&pid) {
                                        uniq_overflow.push(pid);
                                    }
                                }
                            }
                            let u_slice: &[u64] = if uniq_overflow.is_empty() {
                                &uniq_stack[..n_u]
                            } else {
                                &uniq_overflow
                            };
                            let track_strata = !acc.strata_overflowed;
                            for &pid in u_slice {
                                let p_idx = pid as usize;
                                if p_idx < dense_cap {
                                    acc.totals[p_idx] = acc.totals[p_idx].saturating_add(1);
                                    if track_strata {
                                        acc.strata_player_counts[s_idx][p_idx] =
                                            acc.strata_player_counts[s_idx][p_idx]
                                                .saturating_add(1);
                                    }
                                } else {
                                    *acc.overflow_totals.entry(pid).or_insert(0) += 1;
                                    *acc.overflow_stratum.entry((pid, st)).or_insert(0) += 1;
                                }
                            }
                            if has_tid {
                                acc.strata_tid_hands[s_idx] += 1;
                                for &opp in u_slice {
                                    if opp == tid {
                                        continue;
                                    }
                                    let o_idx = opp as usize;
                                    if o_idx < dense_cap {
                                        acc.pair_counts[o_idx] =
                                            acc.pair_counts[o_idx].saturating_add(1);
                                    } else {
                                        let key = ordered_pair(tid, opp);
                                        *acc.overflow_pair_counts.entry(key).or_insert(0) += 1;
                                    }
                                }
                            }
                        }
                        Ok(acc)
                    },
                )
                .try_reduce(
                    || FusedHotThreadAcc::new(dense_cap, max_fused_strata),
                    |a, b| Ok(a.merge(b)),
                )
        })?;

        total_hands = fused.total_hands;
        for ((st, h), slots) in fused
            .strata_keys
            .iter()
            .copied()
            .zip(fused.strata_hands.iter().copied())
            .zip(fused.strata_seat_slots.iter().copied())
        {
            if h > 0 {
                *stratum_hands.entry(st).or_insert(0) += h;
                *stratum_seat_slots.entry(st).or_insert(0) += slots;
            }
        }
        for (k, v) in fused.overflow_pair_counts {
            *pair_counts.entry(k).or_insert(0) += v;
        }
        for (opp_idx, &obs_u32) in fused.pair_counts.iter().enumerate() {
            if obs_u32 == 0 {
                continue;
            }
            let obs = obs_u32 as u64;
            if obs >= cfg.min_shared_hands {
                pair_counts.insert(ordered_pair(tid, opp_idx as u64), obs);
            } else {
                extra_nonqual_pairs_seen += 1;
            }
        }
        if (tid as usize) < dense_cap {
            let tid_tot = fused.totals[tid as usize] as u64;
            if tid_tot > 0 {
                player_totals.insert(tid, tid_tot);
            }
        } else if let Some(&t) = fused.overflow_totals.get(&tid) {
            if t > 0 {
                player_totals.insert(tid, t);
            }
        }

        if !fused.strata_overflowed {
            // Collect strata where `tid` played >= 1 hand (`expected` ignores all others!).
            let mut hero_s_idxs: Vec<(usize, Stratum)> = Vec::new();
            for (s_idx, &st) in fused.strata_keys.iter().enumerate() {
                let tid_c = if (tid as usize) < dense_cap {
                    fused.strata_player_counts[s_idx][tid as usize] as u64
                } else {
                    *fused.overflow_stratum.get(&(tid, st)).unwrap_or(&0)
                };
                if tid_c > 0 {
                    player_stratum.insert((tid, st), tid_c);
                    hero_s_idxs.push((s_idx, st));
                }
            }
            for &(pa, pb) in pair_counts.keys() {
                let opp = if pa == tid { pb } else { pa };
                if opp == tid {
                    continue;
                }
                if (opp as usize) < dense_cap {
                    let tot = fused.totals[opp as usize] as u64;
                    if tot > 0 {
                        player_totals.insert(opp, tot);
                    }
                    for &(s_idx, st) in &hero_s_idxs {
                        let c = fused.strata_player_counts[s_idx][opp as usize] as u64;
                        if c > 0 {
                            player_stratum.insert((opp, st), c);
                        }
                    }
                } else {
                    if let Some(&tot) = fused.overflow_totals.get(&opp) {
                        if tot > 0 {
                            player_totals.insert(opp, tot);
                        }
                    }
                    for &(_, st) in &hero_s_idxs {
                        if let Some(&c) = fused.overflow_stratum.get(&(opp, st)) {
                            if c > 0 {
                                player_stratum.insert((opp, st), c);
                            }
                        }
                    }
                }
            }
            fused_p2_done = true;
        } else {
            for (s_idx, &st) in fused.strata_keys.iter().enumerate() {
                let tid_c = fused.strata_tid_hands[s_idx];
                if tid_c > 0 {
                    player_stratum.insert((tid, st), tid_c);
                }
            }
        }
    }

    if !can_fused_single_pass {
    let use_shared_p1_atomics = dense_cap > COSEAT_PASS1_ATOMIC_THRESHOLD_CAP;
    let shared_p1_counts: Vec<AtomicU32> = if use_shared_p1_atomics {
        (0..dense_cap).map(|_| AtomicU32::new(0)).collect()
    } else {
        Vec::new()
    };

    enum Pass1Task {
        HotFusedChunk {
            seg_idx: usize,
            h_start: usize,
            h_end: usize,
        },
        WholeSegment(usize),
    }

    let mut p1_tasks: Vec<Pass1Task> = Vec::with_capacity(candidate_segs.len().max(64));
    let chunk_hot_p1 = defer_target_evidence && candidate_segs.len() < 32;
    for (seg_idx, seg) in candidate_segs.iter().enumerate() {
        if chunk_hot_p1 {
            if let Some(tid) = target_id {
                let hands_len = seg.hands().len();
                let tid_csr_cnt = seg.player_csr_entry(tid).map_or(0, |e| e.count);
                if tid_csr_cnt > 0
                    && hands_len > COSEAT_HOT_CHUNK_HANDS
                    && seg.hand_seats_hot().is_some()
                    && (tid_csr_cnt as u64).saturating_mul(32) >= hands_len as u64
                {
                    let mut h_start = 0usize;
                    while h_start < hands_len {
                        let h_end = (h_start + COSEAT_HOT_CHUNK_HANDS).min(hands_len);
                        p1_tasks.push(Pass1Task::HotFusedChunk {
                            seg_idx,
                            h_start,
                            h_end,
                        });
                        h_start = h_end;
                    }
                    continue;
                }
            }
        }
        p1_tasks.push(Pass1Task::WholeSegment(seg_idx));
    }

    let seg_accs: Vec<CoseatSegmentAcc> = antifraud_pool().install(|| {
        p1_tasks
            .par_iter()
            .map(|task| -> Result<CoseatSegmentAcc> {
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let mut acc = CoseatSegmentAcc::default();

                // Fine-grained chunked fused `hand_seats_hot` Pass 1 (eliminates P/E-core wave tail!).
                if let Pass1Task::HotFusedChunk {
                    seg_idx,
                    h_start,
                    h_end,
                } = *task
                {
                    let seg = candidate_segs[seg_idx];
                    let tid = target_id.unwrap();
                    let hands = seg.hands();
                    let hot = seg.hand_seats_hot().unwrap();
                    let player_ids = hot.player_ids();
                    let upload_ids_col = hot.upload_ids_col();
                    let mut local_strata = LocalStrata::default();
                    if dense_cap > 0 && !use_shared_p1_atomics {
                        acc.target_dense_counts = vec![0u32; dense_cap];
                    }
                    let mut opp_stack = [0u64; 16];
                    let mut opp_overflow: Vec<u64> = Vec::new();
                    for h_idx in h_start..h_end {
                        if (h_idx & 1023) == 0 && is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        let hand = &hands[h_idx];
                        if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                            || hand.n_players < 2
                            || (cfg.hu_only && hand.n_players != 2)
                            || !compiled.matches_hand_header(hand)
                        {
                            continue;
                        }
                        acc.total_hands += 1;
                        let s_idx = local_strata.idx((hand.room_id, hand.format, hand.bb_units));
                        local_strata.hands[s_idx] += 1;
                        local_strata.seat_slots[s_idx] += hand.n_players as u64;

                        let range = hot.hand_seat_range(h_idx);
                        let pids = &player_ids[range.clone()];
                        let has_tid = if has_tombstones {
                            if let Some(ucol) = upload_ids_col {
                                let mut found = false;
                                for (off, &p) in pids.iter().enumerate() {
                                    if p == tid
                                        && !db.is_upload_tombstoned(ucol[range.start + off])
                                    {
                                        found = true;
                                        break;
                                    }
                                }
                                found
                            } else {
                                pids.contains(&tid)
                            }
                        } else {
                            pids.contains(&tid)
                        };
                        if !has_tid {
                            continue;
                        }
                        local_strata.tid_hands[s_idx] += 1;

                        let mut n_opps = 0usize;
                        opp_overflow.clear();
                        for (off, &opp) in pids.iter().enumerate() {
                            if opp == tid {
                                continue;
                            }
                            if has_tombstones {
                                if let Some(ucol) = upload_ids_col {
                                    if db.is_upload_tombstoned(ucol[range.start + off]) {
                                        continue;
                                    }
                                }
                            }
                            if let Some(ref fset) = focus_set {
                                if !fset.contains(&opp) {
                                    continue;
                                }
                            }
                            if n_opps < 16 {
                                if !opp_stack[..n_opps].contains(&opp) {
                                    opp_stack[n_opps] = opp;
                                    n_opps += 1;
                                }
                            } else {
                                if opp_overflow.is_empty() {
                                    opp_overflow.extend_from_slice(&opp_stack);
                                }
                                if !opp_overflow.contains(&opp) {
                                    opp_overflow.push(opp);
                                }
                            }
                        }
                        let opp_slice: &[u64] = if opp_overflow.is_empty() {
                            &opp_stack[..n_opps]
                        } else {
                            &opp_overflow
                        };
                        for &opp in opp_slice {
                            if use_shared_p1_atomics && (opp as usize) < shared_p1_counts.len() {
                                shared_p1_counts[opp as usize].fetch_add(1, Ordering::Relaxed);
                            } else if (opp as usize) < acc.target_dense_counts.len() {
                                acc.target_dense_counts[opp as usize] =
                                    acc.target_dense_counts[opp as usize].saturating_add(1);
                            } else {
                                let key = ordered_pair(tid, opp);
                                *acc.pair_counts.entry(key).or_insert(0) += 1;
                            }
                        }
                    }
                    local_strata.flush_into(&mut acc, Some(tid));
                    return Ok(acc);
                }

                let Pass1Task::WholeSegment(seg_idx) = *task else {
                    unreachable!();
                };
                let seg = candidate_segs[seg_idx];
                let hands = seg.hands();
                if hands.is_empty() {
                    return Ok(acc);
                }

                // Fast focused paths when no player-level filter is active:
                // 1) Stratum totals straight from mmap `hands.bin` (0 decompression, 0 SipHash via LocalStrata!)
                // 2) Zero-Zstd `hand_seats_hot` or bulk/CSR with dense flat/atomic arrays for `target_id` or `focus_ids`!
                if !has_player_filter && (target_id.is_some() || focus_ids.is_some()) {
                    if let Some(tid) = target_id {
                        let tid_csr_cnt = seg.player_csr_entry(tid).map_or(0, |e| e.count);
                        let mut local_strata = LocalStrata::default();

                        // Case A: target player did not play in this segment — stratum totals only (0 Zstd, 0 hot reads).
                        if tid_csr_cnt == 0 {
                            for (h_loop_idx, hand) in hands.iter().enumerate() {
                                if (h_loop_idx & 1023) == 0 && is_cancelled() {
                                    return Err(AntiFraudError::Stats(
                                        pd_stats::StatsError::Cancelled,
                                    ));
                                }
                                if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                                    || hand.n_players < 2
                                    || (cfg.hu_only && hand.n_players != 2)
                                    || !compiled.matches_hand_header(hand)
                                {
                                    continue;
                                }
                                acc.total_hands += 1;
                                let s_idx =
                                    local_strata.idx((hand.room_id, hand.format, hand.bb_units));
                                local_strata.hands[s_idx] += 1;
                                local_strata.seat_slots[s_idx] += hand.n_players as u64;
                            }
                            local_strata.flush_into(&mut acc, None);
                            return Ok(acc);
                        }

                        // Case B: `hand_seats_hot` present & dense target player -> FUSED single-pass zero-Zstd loop!
                        // Skips `read_player_hands_ephemeral(tid)` Zstd decompression entirely!
                        if let Some(hot) = seg
                            .hand_seats_hot()
                            .filter(|_| (tid_csr_cnt as u64).saturating_mul(32) >= hands.len() as u64)
                        {
                            let player_ids = hot.player_ids();
                            let upload_ids_col = hot.upload_ids_col();
                            if dense_cap > 0 && !use_shared_p1_atomics {
                                acc.target_dense_counts = vec![0u32; dense_cap];
                            }
                            let mut opp_stack = [0u64; 16];
                            let mut opp_overflow: Vec<u64> = Vec::new();
                            for (h_idx, hand) in hands.iter().enumerate() {
                                if (h_idx & 1023) == 0 && is_cancelled() {
                                    return Err(AntiFraudError::Stats(
                                        pd_stats::StatsError::Cancelled,
                                    ));
                                }
                                if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                                    || hand.n_players < 2
                                    || (cfg.hu_only && hand.n_players != 2)
                                    || !compiled.matches_hand_header(hand)
                                {
                                    continue;
                                }
                                acc.total_hands += 1;
                                let s_idx =
                                    local_strata.idx((hand.room_id, hand.format, hand.bb_units));
                                local_strata.hands[s_idx] += 1;
                                local_strata.seat_slots[s_idx] += hand.n_players as u64;

                                let range = hot.hand_seat_range(h_idx);
                                let pids = &player_ids[range.clone()];
                                // Fast L1 scan: does this hand contain `tid`?
                                let has_tid = if has_tombstones {
                                    if let Some(ucol) = upload_ids_col {
                                        let mut found = false;
                                        for (off, &p) in pids.iter().enumerate() {
                                            if p == tid
                                                && !db.is_upload_tombstoned(ucol[range.start + off])
                                            {
                                                found = true;
                                                break;
                                            }
                                        }
                                        found
                                    } else {
                                        pids.contains(&tid)
                                    }
                                } else {
                                    pids.contains(&tid)
                                };
                                if !has_tid {
                                    continue;
                                }
                                local_strata.tid_hands[s_idx] += 1;

                                // Collect unique live opponents in this hand without heap allocation.
                                let mut n_opps = 0usize;
                                opp_overflow.clear();
                                for (off, &opp) in pids.iter().enumerate() {
                                    if opp == tid {
                                        continue;
                                    }
                                    if has_tombstones {
                                        if let Some(ucol) = upload_ids_col {
                                            if db.is_upload_tombstoned(ucol[range.start + off]) {
                                                continue;
                                            }
                                        }
                                    }
                                    if let Some(ref fset) = focus_set {
                                        if !fset.contains(&opp) {
                                            continue;
                                        }
                                    }
                                    if n_opps < 16 {
                                        if !opp_stack[..n_opps].contains(&opp) {
                                            opp_stack[n_opps] = opp;
                                            n_opps += 1;
                                        }
                                    } else {
                                        if opp_overflow.is_empty() {
                                            opp_overflow.extend_from_slice(&opp_stack);
                                        }
                                        if !opp_overflow.contains(&opp) {
                                            opp_overflow.push(opp);
                                        }
                                    }
                                }
                                let opp_slice: &[u64] = if opp_overflow.is_empty() {
                                    &opp_stack[..n_opps]
                                } else {
                                    &opp_overflow
                                };
                                for &opp in opp_slice {
                                    if use_shared_p1_atomics
                                        && (opp as usize) < shared_p1_counts.len()
                                    {
                                        shared_p1_counts[opp as usize]
                                            .fetch_add(1, Ordering::Relaxed);
                                    } else if (opp as usize) < acc.target_dense_counts.len() {
                                        acc.target_dense_counts[opp as usize] = acc
                                            .target_dense_counts[opp as usize]
                                            .saturating_add(1);
                                    } else {
                                        let key = ordered_pair(tid, opp);
                                        *acc.pair_counts.entry(key).or_insert(0) += 1;
                                    }
                                }
                            }
                            local_strata.flush_into(&mut acc, Some(tid));
                            return Ok(acc);
                        }

                        // Cases C/D: stratum totals from mmap `hands.bin`, then CSR `tid` hands.
                        for (h_loop_idx, hand) in hands.iter().enumerate() {
                            if (h_loop_idx & 1023) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                                || hand.n_players < 2
                                || (cfg.hu_only && hand.n_players != 2)
                                || !compiled.matches_hand_header(hand)
                            {
                                continue;
                            }
                            acc.total_hands += 1;
                            let s_idx =
                                local_strata.idx((hand.room_id, hand.format, hand.bb_units));
                            local_strata.hands[s_idx] += 1;
                            local_strata.seat_slots[s_idx] += hand.n_players as u64;
                        }

                        let recs = seg.read_player_hands_ephemeral(tid)?;
                        let mut tid_h_idxs: Vec<u32> = Vec::with_capacity(recs.len());
                        for (rec_idx, rec) in recs.into_iter().enumerate() {
                            if (rec_idx & 0xFF) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            if has_tombstones && db.is_upload_tombstoned(rec.upload_id) {
                                continue;
                            }
                            let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                continue;
                            };
                            if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                                || hand.n_players < 2
                                || (cfg.hu_only && hand.n_players != 2)
                                || !compiled.matches_hand_header(hand)
                            {
                                continue;
                            }
                            tid_h_idxs.push(rec.hand_local_idx);
                        }
                        tid_h_idxs.sort_unstable();
                        tid_h_idxs.dedup();
                        if tid_h_idxs.is_empty() {
                            local_strata.flush_into(&mut acc, None);
                            return Ok(acc);
                        }

                        for &h_idx in &tid_h_idxs {
                            let hand = &hands[h_idx as usize];
                            let s_idx =
                                local_strata.idx((hand.room_id, hand.format, hand.bb_units));
                            local_strata.tid_hands[s_idx] += 1;
                        }
                        local_strata.flush_into(&mut acc, Some(tid));

                        if let Some(hot) = seg.hand_seats_hot() {
                            // Sparse `tid` with `hand_seats_hot`: probe only `tid_h_idxs` + dense/atomic counts (0 SipHash!).
                            let player_ids = hot.player_ids();
                            let upload_ids_col = hot.upload_ids_col();
                            if dense_cap > 0 && !use_shared_p1_atomics {
                                acc.target_dense_counts = vec![0u32; dense_cap];
                            }
                            let mut opp_stack = [0u64; 16];
                            let mut opp_overflow: Vec<u64> = Vec::new();
                            for (i_h, &h_idx) in tid_h_idxs.iter().enumerate() {
                                if (i_h & 1023) == 0 && is_cancelled() {
                                    return Err(AntiFraudError::Stats(
                                        pd_stats::StatsError::Cancelled,
                                    ));
                                }
                                let range = hot.hand_seat_range(h_idx as usize);
                                let pids = &player_ids[range.clone()];
                                let mut n_opps = 0usize;
                                opp_overflow.clear();
                                for (off, &opp) in pids.iter().enumerate() {
                                    if opp == tid {
                                        continue;
                                    }
                                    if has_tombstones {
                                        if let Some(ucol) = upload_ids_col {
                                            if db.is_upload_tombstoned(ucol[range.start + off]) {
                                                continue;
                                            }
                                        }
                                    }
                                    if let Some(ref fset) = focus_set {
                                        if !fset.contains(&opp) {
                                            continue;
                                        }
                                    }
                                    if n_opps < 16 {
                                        if !opp_stack[..n_opps].contains(&opp) {
                                            opp_stack[n_opps] = opp;
                                            n_opps += 1;
                                        }
                                    } else {
                                        if opp_overflow.is_empty() {
                                            opp_overflow.extend_from_slice(&opp_stack);
                                        }
                                        if !opp_overflow.contains(&opp) {
                                            opp_overflow.push(opp);
                                        }
                                    }
                                }
                                let opp_slice: &[u64] = if opp_overflow.is_empty() {
                                    &opp_stack[..n_opps]
                                } else {
                                    &opp_overflow
                                };
                                for &opp in opp_slice {
                                    if use_shared_p1_atomics
                                        && (opp as usize) < shared_p1_counts.len()
                                    {
                                        shared_p1_counts[opp as usize]
                                            .fetch_add(1, Ordering::Relaxed);
                                    } else if (opp as usize) < acc.target_dense_counts.len() {
                                        acc.target_dense_counts[opp as usize] = acc
                                            .target_dense_counts[opp as usize]
                                            .saturating_add(1);
                                    } else {
                                        let key = ordered_pair(tid, opp);
                                        *acc.pair_counts.entry(key).or_insert(0) += 1;
                                    }
                                }
                            }
                        } else if tid_h_idxs.len() <= 2 {
                            let mut hp_blk_cache: HashMap<(u32, usize), Vec<PlayerHandRec>> =
                                HashMap::new();
                            let mut opp_pids: Vec<u64> = Vec::with_capacity(10);
                            for &h_idx in &tid_h_idxs {
                                opp_pids.clear();
                                for p in seg.hand_players_ephemeral_cached(h_idx, &mut hp_blk_cache)
                                {
                                    if (has_tombstones && db.is_upload_tombstoned(p.upload_id))
                                        || p.player_id == tid
                                    {
                                        continue;
                                    }
                                    if let Some(ref fset) = focus_set {
                                        if !fset.contains(&p.player_id) {
                                            continue;
                                        }
                                    }
                                    opp_pids.push(p.player_id);
                                }
                                opp_pids.sort_unstable();
                                opp_pids.dedup();
                                for &opp in &opp_pids {
                                    if use_shared_p1_atomics
                                        && (opp as usize) < shared_p1_counts.len()
                                    {
                                        shared_p1_counts[opp as usize]
                                            .fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        let key = ordered_pair(tid, opp);
                                        *acc.pair_counts.entry(key).or_insert(0) += 1;
                                    }
                                }
                            }
                        } else {
                            // Cold path: bitset + single sequential bulk pass over `player_hands.zst`!
                            // Because `player_hands.zst` is sorted by `(player_id, hand_uid, seat_idx)`,
                            // all hits of an opponent are contiguous -> ZERO per-hit SipHash!
                            let mut hand_bits = vec![0u64; (hands.len() + 63) >> 6];
                            for &h_idx in &tid_h_idxs {
                                let i = h_idx as usize;
                                hand_bits[i >> 6] |= 1u64 << (i & 63);
                            }
                            if dense_cap > 0 && !use_shared_p1_atomics {
                                acc.target_dense_counts = vec![0u32; dense_cap];
                            }
                            let cancel_flag = AtomicBool::new(false);
                            let mut cancelled = false;
                            let mut ph_blk_buf: Vec<PlayerHandRec> = Vec::new();
                            let mut ph_comp_buf: Vec<u8> = Vec::new();
                            let mut cur_opp = u64::MAX;
                            let mut cur_opp_cnt = 0u32;
                            let mut last_h_idx = u32::MAX;

                            let flush_cur_opp =
                                |cur_opp: u64, cur_opp_cnt: u32, acc: &mut CoseatSegmentAcc| {
                                    if cur_opp == u64::MAX || cur_opp_cnt == 0 {
                                        return;
                                    }
                                    if use_shared_p1_atomics
                                        && (cur_opp as usize) < shared_p1_counts.len()
                                    {
                                        shared_p1_counts[cur_opp as usize]
                                            .fetch_add(cur_opp_cnt, Ordering::Relaxed);
                                    } else if (cur_opp as usize) < acc.target_dense_counts.len() {
                                        acc.target_dense_counts[cur_opp as usize] = acc
                                            .target_dense_counts[cur_opp as usize]
                                            .saturating_add(cur_opp_cnt);
                                    } else {
                                        let key = ordered_pair(tid, cur_opp);
                                        *acc.pair_counts.entry(key).or_insert(0) +=
                                            cur_opp_cnt as u64;
                                    }
                                };

                            let bulk_res = seg.for_each_player_block_bulk_cancellable(
                                Some(&cancel_flag),
                                &mut ph_blk_buf,
                                &mut ph_comp_buf,
                                |blk| {
                                    if cancelled {
                                        return;
                                    }
                                    if is_cancelled() {
                                        cancel_flag.store(true, Ordering::Relaxed);
                                        cancelled = true;
                                        return;
                                    }
                                    for rec in blk {
                                        let h_idx_u = rec.hand_local_idx;
                                        let h_idx = h_idx_u as usize;
                                        if h_idx >= hands.len()
                                            || ((hand_bits[h_idx >> 6] >> (h_idx & 63)) & 1) == 0
                                        {
                                            continue;
                                        }
                                        let opp = rec.player_id;
                                        if opp == tid
                                            || (has_tombstones
                                                && db.is_upload_tombstoned(rec.upload_id))
                                        {
                                            continue;
                                        }
                                        if let Some(ref fset) = focus_set {
                                            if !fset.contains(&opp) {
                                                continue;
                                            }
                                        }
                                        if opp != cur_opp {
                                            flush_cur_opp(cur_opp, cur_opp_cnt, &mut acc);
                                            cur_opp = opp;
                                            cur_opp_cnt = 0;
                                        } else if h_idx_u == last_h_idx {
                                            continue;
                                        }
                                        last_h_idx = h_idx_u;
                                        cur_opp_cnt = cur_opp_cnt.saturating_add(1);
                                    }
                                },
                            );
                            if cancelled
                                || matches!(bulk_res, Err(pd_storage::StorageError::Cancelled))
                            {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            bulk_res?;
                            flush_cur_opp(cur_opp, cur_opp_cnt, &mut acc);
                        }
                        return Ok(acc);
                    }

                    // Focus-set path (no target_id): fast LocalStrata totals over `hands.bin`.
                    let mut local_strata = LocalStrata::default();
                    for (h_loop_idx, hand) in hands.iter().enumerate() {
                        if (h_loop_idx & 1023) == 0 && is_cancelled() {
                            return Err(AntiFraudError::Stats(
                                pd_stats::StatsError::Cancelled,
                            ));
                        }
                        if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                            || hand.n_players < 2
                            || (cfg.hu_only && hand.n_players != 2)
                            || !compiled.matches_hand_header(hand)
                        {
                            continue;
                        }
                        acc.total_hands += 1;
                        let s_idx = local_strata.idx((hand.room_id, hand.format, hand.bb_units));
                        local_strata.hands[s_idx] += 1;
                        local_strata.seat_slots[s_idx] += hand.n_players as u64;
                    }
                    local_strata.flush_into(&mut acc, None);

                    let f_ids = focus_ids.as_ref().unwrap();
                    let f_members = focus_members.as_ref().unwrap();
                    let fset = focus_set.as_ref().unwrap();
                    let mut use_hot_focus = true;
                    if f_ids.len() <= 256 {
                        let mut est_seats = 0u64;
                        for &pid in f_ids {
                            if let Some(e) = seg.player_csr_entry(pid) {
                                est_seats = est_seats.saturating_add(e.count as u64);
                            }
                        }
                        if est_seats == 0 {
                            return Ok(acc);
                        }
                        use_hot_focus =
                            est_seats.saturating_mul(16) >= seg.header().n_player_hands;
                    }
                    let mut focus_entries: Vec<(u32, u64)> = Vec::new();
                    let cancel_flag = AtomicBool::new(false);
                    if let Some(hot) = seg.hand_seats_hot().filter(|_| use_hot_focus) {
                        let player_ids = hot.player_ids();
                        let upload_ids_col = hot.upload_ids_col();
                        let small_linear = f_ids.len() <= 16;
                        for (h_idx, hand) in hands.iter().enumerate() {
                            if (h_idx & 4095) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                                || hand.n_players < 2
                                || (cfg.hu_only && hand.n_players != 2)
                                || !compiled.matches_hand_header(hand)
                            {
                                continue;
                            }
                            for slot in hot.hand_seat_range(h_idx) {
                                let pid = player_ids[slot];
                                let matched_pid = if small_linear {
                                    f_ids.contains(&pid)
                                } else {
                                    fset.contains(&pid)
                                };
                                if !matched_pid {
                                    continue;
                                }
                                if has_tombstones
                                    && upload_ids_col
                                        .is_some_and(|c| db.is_upload_tombstoned(c[slot]))
                                {
                                    continue;
                                }
                                focus_entries.push((h_idx as u32, pid));
                            }
                        }
                    } else if f_ids.len() <= 256 {
                        let recs = read_multi_player_hands_polled(
                            seg,
                            f_members,
                            0,
                            is_cancelled,
                            |rec, _, _| {
                                if db.is_upload_tombstoned(rec.upload_id) {
                                    return false;
                                }
                                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                    return false;
                                };
                                !db.is_upload_tombstoned(hand.upload_id)
                                    && hand.n_players >= 2
                                    && (!cfg.hu_only || hand.n_players == 2)
                                    && compiled.matches_hand_header(hand)
                            },
                        )?;
                        focus_entries.reserve(recs.len());
                        for rec in recs {
                            focus_entries.push((rec.hand_local_idx, rec.player_id));
                        }
                    } else {
                        let mut cancelled = false;
                        let mut ph_blk_buf: Vec<PlayerHandRec> = Vec::new();
                        let mut ph_comp_buf: Vec<u8> = Vec::new();
                        let bulk_res = seg.for_each_player_block_bulk_cancellable(
                            Some(&cancel_flag),
                            &mut ph_blk_buf,
                            &mut ph_comp_buf,
                            |blk| {
                                if cancelled {
                                    return;
                                }
                                if is_cancelled() {
                                    cancel_flag.store(true, Ordering::Relaxed);
                                    cancelled = true;
                                    return;
                                }
                                for rec in blk {
                                    if !fset.contains(&rec.player_id)
                                        || db.is_upload_tombstoned(rec.upload_id)
                                    {
                                        continue;
                                    }
                                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                        continue;
                                    };
                                    if db.is_upload_tombstoned(hand.upload_id)
                                        || hand.n_players < 2
                                        || (cfg.hu_only && hand.n_players != 2)
                                        || !compiled.matches_hand_header(hand)
                                    {
                                        continue;
                                    }
                                    focus_entries.push((rec.hand_local_idx, rec.player_id));
                                }
                            },
                        );
                        if cancelled || matches!(bulk_res, Err(pd_storage::StorageError::Cancelled))
                        {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        bulk_res?;
                    }

                    if !focus_entries.is_empty() {
                        focus_entries.sort_unstable();
                        focus_entries.dedup();

                        let mut group_idx = 0usize;
                        let mut i = 0usize;
                        while i < focus_entries.len() {
                            if (group_idx & 0xFF) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            group_idx += 1;
                            let h_idx = focus_entries[i].0;
                            let start = i;
                            i += 1;
                            while i < focus_entries.len() && focus_entries[i].0 == h_idx {
                                i += 1;
                            }
                            let hand = &hands[h_idx as usize];
                            let stratum: Stratum = (hand.room_id, hand.format, hand.bb_units);
                            let group = &focus_entries[start..i];
                            for &(_, pid) in group {
                                *acc.player_totals.entry(pid).or_insert(0) += 1;
                                *acc.player_stratum.entry((pid, stratum)).or_insert(0) += 1;
                            }
                            if group.len() >= 2 {
                                for a in 0..group.len() {
                                    for b in (a + 1)..group.len() {
                                        let key = ordered_pair(group[a].1, group[b].1);
                                        *acc.pair_counts.entry(key).or_insert(0) += 1;
                                        if cfg.max_evidence_hands > 0 {
                                            let ev = acc.pair_evidence.entry(key).or_default();
                                            if ev.len() < cfg.max_evidence_hands {
                                                ev.push(hand.hand_uid);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    return Ok(acc);
                }

                // Full-DB (or focused with player-level filter) single-pass ephemeral segment scan:
                // Decompresses `player_hands.zst` ONCE per segment (0 LRU thrash, 0 OnceLock RAM).
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let all_ph = seg.read_all_player_hands_ephemeral()?;
                let hp_idx = seg.hand_players_index();
                let fallback_groups = if hp_idx.is_none() {
                    Some(build_hand_groups_fallback(hands.len(), &all_ph))
                } else {
                    None
                };

                let mut hand_pids: Vec<u64> = Vec::with_capacity(10);
                for (local_idx, hand) in hands.iter().enumerate() {
                    if (local_idx & 0xFF) == 0 && is_cancelled() {
                        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                    }
                    if db.is_upload_tombstoned(hand.upload_id) {
                        continue;
                    }
                    if cfg.hu_only && hand.n_players != 2 {
                        continue;
                    }
                    let pos_slice: &[u32] = if let Some((offsets, positions)) = hp_idx {
                        let s = offsets[local_idx] as usize;
                        let e = offsets[local_idx + 1] as usize;
                        positions.get(s..e).unwrap_or(&[])
                    } else {
                        fallback_groups
                            .as_ref()
                            .and_then(|g| g.get(local_idx))
                            .map(Vec::as_slice)
                            .unwrap_or(&[])
                    };
                    if pos_slice.len() < 2 {
                        continue;
                    }
                    let Some(first_p) = all_ph.get(pos_slice[0] as usize) else {
                        continue;
                    };
                    if !compiled.matches_hand(hand, first_p) {
                        continue;
                    }

                    acc.total_hands += 1;
                    let stratum: Stratum = (hand.room_id, hand.format, hand.bb_units);
                    *acc.stratum_hands.entry(stratum).or_insert(0) += 1;
                    *acc.stratum_seat_slots.entry(stratum).or_insert(0) += pos_slice.len() as u64;

                    hand_pids.clear();
                    for &pos in pos_slice {
                        if let Some(p) = all_ph.get(pos as usize) {
                            if db.is_upload_tombstoned(p.upload_id) {
                                continue;
                            }
                            if target_id.is_none() {
                                if let Some(ref fset) = focus_set {
                                    if !fset.contains(&p.player_id) {
                                        continue;
                                    }
                                }
                            } else if let Some(ref fset) = focus_set {
                                if Some(p.player_id) != target_id && !fset.contains(&p.player_id) {
                                    continue;
                                }
                            }
                            *acc.player_totals.entry(p.player_id).or_insert(0) += 1;
                            *acc.player_stratum
                                .entry((p.player_id, stratum))
                                .or_insert(0) += 1;
                            hand_pids.push(p.player_id);
                        }
                    }

                    for i in 0..hand_pids.len() {
                        for j in (i + 1)..hand_pids.len() {
                            let pa = hand_pids[i];
                            let pb = hand_pids[j];
                            if pa == pb {
                                continue;
                            }
                            if let Some(tid) = target_id {
                                if pa != tid && pb != tid {
                                    continue;
                                }
                            }
                            let key = ordered_pair(pa, pb);
                            *acc.pair_counts.entry(key).or_insert(0) += 1;
                            if cfg.max_evidence_hands > 0 {
                                let ev = acc.pair_evidence.entry(key).or_default();
                                if ev.len() < cfg.max_evidence_hands {
                                    ev.push(hand.hand_uid);
                                }
                            }
                        }
                    }
                }

                Ok(acc)
            })
            .collect::<Result<Vec<_>>>()
    })?;

    let mut global_dense_counts: Vec<u64> = if dense_cap > 0 && !use_shared_p1_atomics {
        vec![0u64; dense_cap]
    } else {
        Vec::new()
    };

    for part in seg_accs {
        total_hands += part.total_hands;
        for (k, v) in part.stratum_hands {
            *stratum_hands.entry(k).or_insert(0) += v;
        }
        for (k, v) in part.stratum_seat_slots {
            *stratum_seat_slots.entry(k).or_insert(0) += v;
        }
        for (k, v) in part.player_stratum {
            *player_stratum.entry(k).or_insert(0) += v;
        }
        for (k, v) in part.player_totals {
            *player_totals.entry(k).or_insert(0) += v;
        }
        for (k, v) in part.pair_counts {
            *pair_counts.entry(k).or_insert(0) += v;
        }
        if !part.target_dense_counts.is_empty() {
            for (dst, &src) in global_dense_counts
                .iter_mut()
                .zip(part.target_dense_counts.iter())
            {
                *dst += src as u64;
            }
        }
        if cfg.max_evidence_hands > 0 && !defer_target_evidence {
            for (k, evs) in part.pair_evidence {
                let dst = pair_evidence.entry(k).or_default();
                if dst.len() < cfg.max_evidence_hands {
                    let rem = cfg.max_evidence_hands - dst.len();
                    dst.extend(evs.into_iter().take(rem));
                }
            }
        }
    }

    if let Some(tid) = target_id {
        if use_shared_p1_atomics {
            // Merge any overflow `pair_counts` for `opp < dense_cap` into `shared_p1_counts` cleanly.
            let mut to_remove: Vec<(u64, u64)> = Vec::new();
            for (&(pa, pb), &cnt) in &pair_counts {
                if pa == tid || pb == tid {
                    let opp = if pa == tid { pb } else { pa };
                    if (opp as usize) < shared_p1_counts.len() {
                        shared_p1_counts[opp as usize].fetch_add(cnt as u32, Ordering::Relaxed);
                        to_remove.push((pa, pb));
                    }
                }
            }
            for k in to_remove {
                pair_counts.remove(&k);
            }
            for (opp_idx, atom) in shared_p1_counts.into_iter().enumerate() {
                let obs = atom.into_inner() as u64;
                if obs == 0 {
                    continue;
                }
                if obs >= cfg.min_shared_hands {
                    pair_counts.insert(ordered_pair(tid, opp_idx as u64), obs);
                } else {
                    extra_nonqual_pairs_seen += 1;
                }
            }
        } else if !global_dense_counts.is_empty() {
            // Merge any sparse `pair_counts` (e.g. from `<= 2` hand segments) for `opp < dense_cap`
            // into `global_dense_counts` so counts are 100% unified and exact!
            let mut to_remove: Vec<(u64, u64)> = Vec::new();
            for (&(pa, pb), &cnt) in &pair_counts {
                if pa == tid || pb == tid {
                    let opp = if pa == tid { pb } else { pa };
                    if (opp as usize) < global_dense_counts.len() {
                        global_dense_counts[opp as usize] += cnt;
                        to_remove.push((pa, pb));
                    }
                }
            }
            for k in to_remove {
                pair_counts.remove(&k);
            }

            // Insert ONLY qualifying pairs (`obs >= min_shared_hands`) into `pair_counts` while
            // tracking exact `total_pairs_seen`!
            for (opp_idx, &obs) in global_dense_counts.iter().enumerate() {
                if obs == 0 {
                    continue;
                }
                if obs >= cfg.min_shared_hands {
                    pair_counts.insert(ordered_pair(tid, opp_idx as u64), obs);
                } else {
                    extra_nonqual_pairs_seen += 1;
                }
            }
        }
    }
    } // end if !can_fused_single_pass

    // Pass 2 (1-vs-DB path): skipped completely when `fused_p2_done` already computed exact
    // totals & hero-strata in a single zero-atomic pass!
    if !has_player_filter && !fused_p2_done {
        if let Some(tid) = target_id {
            let mut qualifying_opps: Vec<u64> = pair_counts
                .iter()
                .filter(|&(&(pa, pb), &obs)| obs >= cfg.min_shared_hands && (pa == tid || pb == tid))
                .map(|(&(pa, pb), _)| if pa == tid { pb } else { pa })
                .filter(|&opp| opp != tid)
                .collect();
            qualifying_opps.sort_unstable();
            qualifying_opps.dedup();

            if !qualifying_opps.is_empty() {
                let n_qual = qualifying_opps.len();
                let max_qual_pid = *qualifying_opps.last().unwrap();
                let pid_to_q_dense: Option<Vec<u32>> =
                    if max_qual_pid <= COSEAT_PASS2_DENSE_MAX_PID {
                        let mut v = vec![u32::MAX; (max_qual_pid as usize) + 1];
                        for (q_idx, &opp) in qualifying_opps.iter().enumerate() {
                            v[opp as usize] = q_idx as u32;
                        }
                        Some(v)
                    } else {
                        None
                    };
                let pid_to_q_sparse: Option<HashMap<u64, u32>> = if pid_to_q_dense.is_none() {
                    Some(
                        qualifying_opps
                            .iter()
                            .enumerate()
                            .map(|(q, &opp)| (opp, q as u32))
                            .collect(),
                    )
                } else {
                    None
                };

                // Strictly strata where target `tid` played >= 1 hand (`expected` ignores all other strata).
                let hero_strata_list: Vec<Stratum> = player_stratum
                    .iter()
                    .filter(|&(&(pid, _), &cnt)| pid == tid && cnt > 0)
                    .map(|(&(_, st), _)| st)
                    .collect();
                let n_hero_strata = hero_strata_list.len();
                let hero_stratum_to_idx: HashMap<Stratum, usize> = hero_strata_list
                    .iter()
                    .enumerate()
                    .map(|(i, &st)| (st, i))
                    .collect();
                let flat_cells = n_qual.saturating_mul(n_hero_strata);
                let can_u32 = total_hands < u32::MAX as u64;
                let use_flat_strata =
                    n_hero_strata > 0 && flat_cells <= COSEAT_PASS2_FLAT_STRATA_MAX_CELLS;
                let use_shared_atomic = can_u32
                    && use_flat_strata
                    && flat_cells > COSEAT_PASS2_ATOMIC_THRESHOLD_CELLS;

                let opp_members: Vec<(u64, Option<i64>, Option<i64>)> =
                    qualifying_opps.iter().map(|&opp| (opp, None, None)).collect();

                enum Pass2Task {
                    HotChunk {
                        seg_idx: usize,
                        h_start: usize,
                        h_end: usize,
                    },
                    ColdSeg {
                        seg_idx: usize,
                        use_csr_multi: bool,
                    },
                }

                let mut p2_tasks: Vec<Pass2Task> = Vec::with_capacity(candidate_segs.len().max(64));
                let chunk_hot_p2 = candidate_segs.len() < 32;
                for (seg_idx, seg) in candidate_segs.iter().enumerate() {
                    let hands_len = seg.hands().len();
                    if hands_len == 0 {
                        continue;
                    }
                    let (use_hot_p2, use_csr_multi) = if n_qual <= 256 {
                        let mut present = 0usize;
                        let mut est_seats = 0u64;
                        for &opp in &qualifying_opps {
                            if let Some(e) = seg.player_csr_entry(opp) {
                                present += 1;
                                est_seats = est_seats.saturating_add(e.count as u64);
                            }
                        }
                        if present == 0 {
                            continue;
                        }
                        let dense = est_seats.saturating_mul(16) >= seg.header().n_player_hands;
                        (present >= 4 && dense, n_qual <= 32 || present <= 24 || !dense)
                    } else {
                        (true, false)
                    };
                    if use_hot_p2 && seg.hand_seats_hot().is_some() {
                        if chunk_hot_p2 && hands_len > COSEAT_HOT_CHUNK_HANDS {
                            let mut h_start = 0usize;
                            while h_start < hands_len {
                                let h_end = (h_start + COSEAT_HOT_CHUNK_HANDS).min(hands_len);
                                p2_tasks.push(Pass2Task::HotChunk {
                                    seg_idx,
                                    h_start,
                                    h_end,
                                });
                                h_start = h_end;
                            }
                        } else {
                            p2_tasks.push(Pass2Task::HotChunk {
                                seg_idx,
                                h_start: 0,
                                h_end: hands_len,
                            });
                        }
                    } else {
                        p2_tasks.push(Pass2Task::ColdSeg {
                            seg_idx,
                            use_csr_multi,
                        });
                    }
                }

                let lookup_q = |opp: u64| -> u32 {
                    if let Some(ref dense) = pid_to_q_dense {
                        if (opp as usize) < dense.len() {
                            dense[opp as usize]
                        } else {
                            u32::MAX
                        }
                    } else {
                        pid_to_q_sparse
                            .as_ref()
                            .and_then(|m| m.get(&opp).copied())
                            .unwrap_or(u32::MAX)
                    }
                };

                let run_p2_task = |task: &Pass2Task,
                                   record_fn: &mut dyn FnMut(usize, usize)|
                 -> Result<()> {
                    if is_cancelled() {
                        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                    }
                    let mut last_st: Option<Stratum> = None;
                    let mut last_s_idx: usize = usize::MAX;
                    let mut resolve_hero_st = |hand: &HandRec| -> usize {
                        if n_hero_strata == 0 {
                            return usize::MAX;
                        }
                        let st: Stratum = (hand.room_id, hand.format, hand.bb_units);
                        if last_st == Some(st) {
                            return last_s_idx;
                        }
                        last_st = Some(st);
                        last_s_idx = hero_stratum_to_idx.get(&st).copied().unwrap_or(usize::MAX);
                        last_s_idx
                    };

                    match *task {
                        Pass2Task::HotChunk {
                            seg_idx,
                            h_start,
                            h_end,
                        } => {
                            let seg = candidate_segs[seg_idx];
                            let hands = seg.hands();
                            let hot = seg.hand_seats_hot().unwrap();
                            let player_ids = hot.player_ids();
                            let upload_ids_col = hot.upload_ids_col();
                            let mut q_stack = [0u32; 16];
                            let mut q_overflow: Vec<u32> = Vec::new();
                            for h_idx in h_start..h_end {
                                if (h_idx & 4095) == 0 && is_cancelled() {
                                    return Err(AntiFraudError::Stats(
                                        pd_stats::StatsError::Cancelled,
                                    ));
                                }
                                let hand = &hands[h_idx];
                                if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                                    || hand.n_players < 2
                                    || (cfg.hu_only && hand.n_players != 2)
                                    || !compiled.matches_hand_header(hand)
                                {
                                    continue;
                                }
                                let range = hot.hand_seat_range(h_idx);
                                let pids = &player_ids[range.clone()];
                                let mut n_q = 0usize;
                                q_overflow.clear();
                                for (off, &opp) in pids.iter().enumerate() {
                                    let q = lookup_q(opp);
                                    if q == u32::MAX {
                                        continue;
                                    }
                                    if has_tombstones {
                                        if let Some(ucol) = upload_ids_col {
                                            if db.is_upload_tombstoned(ucol[range.start + off]) {
                                                continue;
                                            }
                                        }
                                    }
                                    if n_q < 16 {
                                        if !q_stack[..n_q].contains(&q) {
                                            q_stack[n_q] = q;
                                            n_q += 1;
                                        }
                                    } else {
                                        if q_overflow.is_empty() {
                                            q_overflow.extend_from_slice(&q_stack);
                                        }
                                        if !q_overflow.contains(&q) {
                                            q_overflow.push(q);
                                        }
                                    }
                                }
                                if n_q == 0 {
                                    continue;
                                }
                                let s_idx = resolve_hero_st(hand);
                                let qs: &[u32] = if q_overflow.is_empty() {
                                    &q_stack[..n_q]
                                } else {
                                    &q_overflow
                                };
                                for &q in qs {
                                    record_fn(q as usize, s_idx);
                                }
                            }
                        }
                        Pass2Task::ColdSeg {
                            seg_idx,
                            use_csr_multi,
                        } => {
                            let seg = candidate_segs[seg_idx];
                            let hands = seg.hands();
                            let cancel_flag = AtomicBool::new(false);
                            if use_csr_multi {
                                let recs = read_multi_player_hands_polled(
                                    seg,
                                    &opp_members,
                                    0,
                                    is_cancelled,
                                    |rec, _, _| {
                                        if has_tombstones && db.is_upload_tombstoned(rec.upload_id)
                                        {
                                            return false;
                                        }
                                        let Some(hand) = hands.get(rec.hand_local_idx as usize)
                                        else {
                                            return false;
                                        };
                                        !(has_tombstones
                                            && db.is_upload_tombstoned(hand.upload_id))
                                            && hand.n_players >= 2
                                            && (!cfg.hu_only || hand.n_players == 2)
                                            && compiled.matches_hand_header(hand)
                                    },
                                )?;
                                let mut cur_pid = u64::MAX;
                                let mut cur_q = u32::MAX;
                                let mut last_h_idx = u32::MAX;
                                for rec in recs {
                                    let opp = rec.player_id;
                                    if opp != cur_pid {
                                        cur_pid = opp;
                                        cur_q = lookup_q(opp);
                                        last_h_idx = u32::MAX;
                                    }
                                    if cur_q == u32::MAX {
                                        continue;
                                    }
                                    let h_idx = rec.hand_local_idx;
                                    if h_idx == last_h_idx {
                                        continue;
                                    }
                                    last_h_idx = h_idx;
                                    let hand = &hands[h_idx as usize];
                                    let s_idx = resolve_hero_st(hand);
                                    record_fn(cur_q as usize, s_idx);
                                }
                            } else {
                                let mut cancelled = false;
                                let mut ph_blk_buf: Vec<PlayerHandRec> = Vec::new();
                                let mut ph_comp_buf: Vec<u8> = Vec::new();
                                let mut cur_pid = u64::MAX;
                                let mut cur_q = u32::MAX;
                                let mut last_h_idx = u32::MAX;
                                let bulk_res = seg.for_each_player_block_bulk_cancellable(
                                    Some(&cancel_flag),
                                    &mut ph_blk_buf,
                                    &mut ph_comp_buf,
                                    |blk| {
                                        if cancelled {
                                            return;
                                        }
                                        if is_cancelled() {
                                            cancel_flag.store(true, Ordering::Relaxed);
                                            cancelled = true;
                                            return;
                                        }
                                        for rec in blk {
                                            let opp = rec.player_id;
                                            if opp != cur_pid {
                                                cur_pid = opp;
                                                cur_q = lookup_q(opp);
                                                last_h_idx = u32::MAX;
                                            }
                                            if cur_q == u32::MAX
                                                || (has_tombstones
                                                    && db.is_upload_tombstoned(rec.upload_id))
                                            {
                                                continue;
                                            }
                                            let h_idx = rec.hand_local_idx;
                                            if h_idx == last_h_idx {
                                                continue;
                                            }
                                            let Some(hand) = hands.get(h_idx as usize) else {
                                                continue;
                                            };
                                            if (has_tombstones
                                                && db.is_upload_tombstoned(hand.upload_id))
                                                || hand.n_players < 2
                                                || (cfg.hu_only && hand.n_players != 2)
                                                || !compiled.matches_hand_header(hand)
                                            {
                                                continue;
                                            }
                                            last_h_idx = h_idx;
                                            let s_idx = resolve_hero_st(hand);
                                            record_fn(cur_q as usize, s_idx);
                                        }
                                    },
                                );
                                if cancelled
                                    || matches!(
                                        bulk_res,
                                        Err(pd_storage::StorageError::Cancelled)
                                    )
                                {
                                    return Err(AntiFraudError::Stats(
                                        pd_stats::StatsError::Cancelled,
                                    ));
                                }
                                bulk_res?;
                            }
                        }
                    }
                    Ok(())
                };

                if use_shared_atomic {
                    let shared_totals: Vec<AtomicU32> =
                        (0..n_qual).map(|_| AtomicU32::new(0)).collect();
                    let shared_strata: Vec<AtomicU32> =
                        (0..flat_cells).map(|_| AtomicU32::new(0)).collect();
                    antifraud_pool().install(|| {
                        p2_tasks.par_iter().try_for_each(|task| -> Result<()> {
                            let mut rec = |q: usize, s_idx: usize| {
                                shared_totals[q].fetch_add(1, Ordering::Relaxed);
                                if s_idx != usize::MAX {
                                    shared_strata[q * n_hero_strata + s_idx]
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                            };
                            run_p2_task(task, &mut rec)
                        })
                    })?;

                    for (q, &opp) in qualifying_opps.iter().enumerate() {
                        let tot = shared_totals[q].load(Ordering::Relaxed) as u64;
                        if tot > 0 {
                            *player_totals.entry(opp).or_insert(0) += tot;
                        }
                        let base = q * n_hero_strata;
                        for (s_idx, &st) in hero_strata_list.iter().enumerate() {
                            let c = shared_strata[base + s_idx].load(Ordering::Relaxed) as u64;
                            if c > 0 {
                                *player_stratum.entry((opp, st)).or_insert(0) += c;
                            }
                        }
                    }
                } else {
                    struct Pass2ThreadAcc {
                        totals: Vec<u64>,
                        flat_strata_u32: Vec<u32>,
                        flat_strata_u64: Vec<u64>,
                        sparse_strata: HashMap<(u32, usize), u64>,
                    }
                    impl Pass2ThreadAcc {
                        fn new(n_qual: usize, n_strata: usize, flat: bool, can_u32: bool) -> Self {
                            let cells = if flat { n_qual * n_strata } else { 0 };
                            Self {
                                totals: vec![0u64; n_qual],
                                flat_strata_u32: if flat && can_u32 {
                                    vec![0u32; cells]
                                } else {
                                    Vec::new()
                                },
                                flat_strata_u64: if flat && !can_u32 {
                                    vec![0u64; cells]
                                } else {
                                    Vec::new()
                                },
                                sparse_strata: HashMap::new(),
                            }
                        }
                        #[inline]
                        fn record(&mut self, q: usize, s_idx: usize, n_strata: usize) {
                            self.totals[q] += 1;
                            if s_idx == usize::MAX {
                                return;
                            }
                            if !self.flat_strata_u32.is_empty() {
                                self.flat_strata_u32[q * n_strata + s_idx] += 1;
                            } else if !self.flat_strata_u64.is_empty() {
                                self.flat_strata_u64[q * n_strata + s_idx] += 1;
                            } else {
                                *self.sparse_strata.entry((q as u32, s_idx)).or_insert(0) += 1;
                            }
                        }
                        fn merge(mut self, other: Self) -> Self {
                            for (d, s) in self.totals.iter_mut().zip(other.totals) {
                                *d += s;
                            }
                            if !self.flat_strata_u32.is_empty() {
                                for (d, s) in
                                    self.flat_strata_u32.iter_mut().zip(other.flat_strata_u32)
                                {
                                    *d += s;
                                }
                            } else if !self.flat_strata_u64.is_empty() {
                                for (d, s) in
                                    self.flat_strata_u64.iter_mut().zip(other.flat_strata_u64)
                                {
                                    *d += s;
                                }
                            } else {
                                for (k, v) in other.sparse_strata {
                                    *self.sparse_strata.entry(k).or_insert(0) += v;
                                }
                            }
                            self
                        }
                    }

                    let merged_p2: Pass2ThreadAcc = antifraud_pool().install(|| {
                        p2_tasks
                            .par_iter()
                            .try_fold(
                                || {
                                    Pass2ThreadAcc::new(
                                        n_qual,
                                        n_hero_strata,
                                        use_flat_strata,
                                        can_u32,
                                    )
                                },
                                |mut tacc, task| -> Result<Pass2ThreadAcc> {
                                    let mut rec = |q: usize, s_idx: usize| {
                                        tacc.record(q, s_idx, n_hero_strata);
                                    };
                                    run_p2_task(task, &mut rec)?;
                                    Ok(tacc)
                                },
                            )
                            .try_reduce(
                                || {
                                    Pass2ThreadAcc::new(
                                        n_qual,
                                        n_hero_strata,
                                        use_flat_strata,
                                        can_u32,
                                    )
                                },
                                |a, b| Ok(a.merge(b)),
                            )
                    })?;

                    for (q, &opp) in qualifying_opps.iter().enumerate() {
                        let tot = merged_p2.totals[q];
                        if tot > 0 {
                            *player_totals.entry(opp).or_insert(0) += tot;
                        }
                    }
                    if !merged_p2.flat_strata_u32.is_empty() {
                        for (q, &opp) in qualifying_opps.iter().enumerate() {
                            let base = q * n_hero_strata;
                            for (s_idx, &st) in hero_strata_list.iter().enumerate() {
                                let c = merged_p2.flat_strata_u32[base + s_idx] as u64;
                                if c > 0 {
                                    *player_stratum.entry((opp, st)).or_insert(0) += c;
                                }
                            }
                        }
                    } else if !merged_p2.flat_strata_u64.is_empty() {
                        for (q, &opp) in qualifying_opps.iter().enumerate() {
                            let base = q * n_hero_strata;
                            for (s_idx, &st) in hero_strata_list.iter().enumerate() {
                                let c = merged_p2.flat_strata_u64[base + s_idx];
                                if c > 0 {
                                    *player_stratum.entry((opp, st)).or_insert(0) += c;
                                }
                            }
                        }
                    } else {
                        for ((q, s_idx), c) in merged_p2.sparse_strata {
                            if c > 0 {
                                let opp = qualifying_opps[q as usize];
                                let st = hero_strata_list[s_idx];
                                *player_stratum.entry((opp, st)).or_insert(0) += c;
                            }
                        }
                    }
                }
            }
        }
    }

    // Build per-player strata map for fast exact expectation calculation
    let mut strata_of_player: HashMap<u64, Vec<(Stratum, u64)>> = HashMap::new();
    for ((pid, st), cnt) in player_stratum {
        strata_of_player.entry(pid).or_default().push((st, cnt));
    }

    let mut edges = Vec::new();
    let mut ratios = Vec::new();
    for (&(pa, pb), &obs) in &pair_counts {
        if obs < cfg.min_shared_hands {
            continue;
        }
        // Expected co-seated hands under random table assignment per stratum:
        // In a stratum with H hands and mean table size m = S / H:
        // E[i, j] = sum_s (n_i,s * n_j,s * (m_s - 1)) / (m_s * H_s) = sum_s n_i,s * n_j,s * (S_s - H_s) / (S_s * H_s)
        // Note: For HU (m=2, S=2H), (2H - H)/(2H * H) = 1 / (2H) — EXACT match with `coplay.py`!
        let mut expected = 0.0f64;
        if let (Some(sa), Some(sb)) = (strata_of_player.get(&pa), strata_of_player.get(&pb)) {
            let sb_map: HashMap<Stratum, u64> = sb.iter().copied().collect();
            for &(st, na) in sa {
                if let Some(&nb) = sb_map.get(&st) {
                    let h = *stratum_hands.get(&st).unwrap_or(&0) as f64;
                    let s = *stratum_seat_slots.get(&st).unwrap_or(&0) as f64;
                    if h > 0.0 && s > h {
                        expected += (na as f64) * (nb as f64) * (s - h) / (s * h);
                    }
                }
            }
        }
        let ratio = if expected > 0.0 {
            Some((obs as f64) / expected)
        } else {
            None
        };
        if ratio.is_some_and(|r| r < cfg.min_ratio) {
            continue;
        }
        if let Some(r) = ratio {
            ratios.push(r);
        }
        let ha = *player_totals.get(&pa).unwrap_or(&0);
        let hb = *player_totals.get(&pb).unwrap_or(&0);
        edges.push(CoseatEdge {
            player_a_id: pa,
            player_a_name: resolve_name(db, pa),
            player_b_id: pb,
            player_b_name: resolve_name(db, pb),
            shared_hands: obs,
            expected_hands: expected,
            ratio_o_over_e: ratio,
            hands_a: ha,
            hands_b: hb,
            share_of_a_pct: if ha > 0 {
                Some(100.0 * (obs as f64) / (ha as f64))
            } else {
                None
            },
            share_of_b_pct: if hb > 0 {
                Some(100.0 * (obs as f64) / (hb as f64))
            } else {
                None
            },
            evidence_hand_uids: pair_evidence.remove(&(pa, pb)).unwrap_or_default(),
        });
    }

    edges.sort_by(|a, b| {
        b.shared_hands
            .cmp(&a.shared_hands)
            .then_with(|| {
                b.ratio_o_over_e
                    .unwrap_or(0.0)
                    .total_cmp(&a.ratio_o_over_e.unwrap_or(0.0))
            })
            .then_with(|| a.player_a_id.cmp(&b.player_a_id))
            .then_with(|| a.player_b_id.cmp(&b.player_b_id))
    });

    // Deferred exact evidence collection for 1-vs-DB target mode:
    // Collects up to `cfg.max_evidence_hands` UIDs in exact ascending `(seg_idx, hand_local_idx)`
    // order strictly for the final flagged `edges` (0.00 ms when 0 edges survive `min_ratio`!).
    if defer_target_evidence && cfg.max_evidence_hands > 0 && !edges.is_empty() {
        if let Some(tid) = target_id {
            let max_ev = cfg.max_evidence_hands;
            let mut remaining: HashSet<u64> = HashSet::with_capacity(edges.len());
            let mut ev_by_opp: HashMap<u64, Vec<u64>> = HashMap::with_capacity(edges.len());
            for e in &edges {
                let opp = if e.player_a_id == tid {
                    e.player_b_id
                } else {
                    e.player_a_id
                };
                if remaining.insert(opp) {
                    ev_by_opp.insert(opp, Vec::with_capacity(max_ev));
                }
            }

            let mut opp_stack = [0u64; 16];
            let mut opp_overflow: Vec<u64> = Vec::new();
            for seg in &candidate_segs {
                if remaining.is_empty() {
                    break;
                }
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let tid_csr_cnt = seg.player_csr_entry(tid).map_or(0, |e| e.count);
                if tid_csr_cnt == 0 {
                    continue;
                }
                let hands = seg.hands();
                if hands.is_empty() {
                    continue;
                }
                if remaining.len() <= 256
                    && !remaining
                        .iter()
                        .any(|&opp| seg.player_csr_entry(opp).is_some())
                {
                    continue;
                }

                if let Some(hot) = seg.hand_seats_hot() {
                    let player_ids = hot.player_ids();
                    let upload_ids_col = hot.upload_ids_col();
                    let dense_tid = (tid_csr_cnt as u64).saturating_mul(32) >= hands.len() as u64;
                    let mut record_hot_hand = |h_idx: usize, hand: &HandRec| -> bool {
                        let range = hot.hand_seat_range(h_idx);
                        let pids = &player_ids[range.clone()];
                        let mut n_opps = 0usize;
                        opp_overflow.clear();
                        for (off, &opp) in pids.iter().enumerate() {
                            if opp == tid || !remaining.contains(&opp) {
                                continue;
                            }
                            if has_tombstones {
                                if let Some(ucol) = upload_ids_col {
                                    if db.is_upload_tombstoned(ucol[range.start + off]) {
                                        continue;
                                    }
                                }
                            }
                            if n_opps < 16 {
                                if !opp_stack[..n_opps].contains(&opp) {
                                    opp_stack[n_opps] = opp;
                                    n_opps += 1;
                                }
                            } else {
                                if opp_overflow.is_empty() {
                                    opp_overflow.extend_from_slice(&opp_stack);
                                }
                                if !opp_overflow.contains(&opp) {
                                    opp_overflow.push(opp);
                                }
                            }
                        }
                        let opp_slice: &[u64] = if opp_overflow.is_empty() {
                            &opp_stack[..n_opps]
                        } else {
                            &opp_overflow
                        };
                        for &opp in opp_slice {
                            if let Some(dst) = ev_by_opp.get_mut(&opp) {
                                dst.push(hand.hand_uid);
                                if dst.len() >= max_ev {
                                    remaining.remove(&opp);
                                }
                            }
                        }
                        remaining.is_empty()
                    };

                    if dense_tid {
                        for (h_idx, hand) in hands.iter().enumerate() {
                            if (h_idx & 1023) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                                || hand.n_players < 2
                                || (cfg.hu_only && hand.n_players != 2)
                                || !compiled.matches_hand_header(hand)
                            {
                                continue;
                            }
                            let range = hot.hand_seat_range(h_idx);
                            let pids = &player_ids[range.clone()];
                            let has_tid = if has_tombstones {
                                if let Some(ucol) = upload_ids_col {
                                    let mut found = false;
                                    for (off, &p) in pids.iter().enumerate() {
                                        if p == tid
                                            && !db.is_upload_tombstoned(ucol[range.start + off])
                                        {
                                            found = true;
                                            break;
                                        }
                                    }
                                    found
                                } else {
                                    pids.contains(&tid)
                                }
                            } else {
                                pids.contains(&tid)
                            };
                            if !has_tid {
                                continue;
                            }
                            if record_hot_hand(h_idx, hand) {
                                break;
                            }
                        }
                    } else {
                        let recs = seg.read_player_hands_ephemeral(tid)?;
                        let mut tid_h_idxs: Vec<u32> = Vec::with_capacity(recs.len());
                        for (rec_idx, rec) in recs.into_iter().enumerate() {
                            if (rec_idx & 0xFF) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            if has_tombstones && db.is_upload_tombstoned(rec.upload_id) {
                                continue;
                            }
                            let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                continue;
                            };
                            if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                                || hand.n_players < 2
                                || (cfg.hu_only && hand.n_players != 2)
                                || !compiled.matches_hand_header(hand)
                            {
                                continue;
                            }
                            tid_h_idxs.push(rec.hand_local_idx);
                        }
                        tid_h_idxs.sort_unstable();
                        tid_h_idxs.dedup();
                        for (i_h, &h_idx) in tid_h_idxs.iter().enumerate() {
                            if (i_h & 1023) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            if record_hot_hand(h_idx as usize, &hands[h_idx as usize]) {
                                break;
                            }
                        }
                    }
                } else {
                    // Cold segment fallback (no `hand_seats_hot`): build `tid` bitset, then CSR or bulk scan.
                    let recs = seg.read_player_hands_ephemeral(tid)?;
                    let mut tid_h_idxs: Vec<u32> = Vec::with_capacity(recs.len());
                    for (rec_idx, rec) in recs.into_iter().enumerate() {
                        if (rec_idx & 0xFF) == 0 && is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        if has_tombstones && db.is_upload_tombstoned(rec.upload_id) {
                            continue;
                        }
                        let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                            continue;
                        };
                        if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                            || hand.n_players < 2
                            || (cfg.hu_only && hand.n_players != 2)
                            || !compiled.matches_hand_header(hand)
                        {
                            continue;
                        }
                        tid_h_idxs.push(rec.hand_local_idx);
                    }
                    tid_h_idxs.sort_unstable();
                    tid_h_idxs.dedup();
                    if tid_h_idxs.is_empty() {
                        continue;
                    }
                    let mut hand_bits = vec![0u64; (hands.len() + 63) >> 6];
                    for &h_idx in &tid_h_idxs {
                        let i = h_idx as usize;
                        hand_bits[i >> 6] |= 1u64 << (i & 63);
                    }

                    if remaining.len() <= 64 {
                        let mut members: Vec<(u64, Option<i64>, Option<i64>)> =
                            remaining.iter().map(|&opp| (opp, None, None)).collect();
                        members.sort_unstable_by_key(|x| x.0);
                        let opp_recs = read_multi_player_hands_polled(
                            seg,
                            &members,
                            0,
                            is_cancelled,
                            |rec, _, _| {
                                let h_idx = rec.hand_local_idx as usize;
                                h_idx < hands.len()
                                    && ((hand_bits[h_idx >> 6] >> (h_idx & 63)) & 1) != 0
                                    && !(has_tombstones && db.is_upload_tombstoned(rec.upload_id))
                            },
                        )?;
                        let mut per_opp_h: HashMap<u64, Vec<u32>> = HashMap::new();
                        for rec in opp_recs {
                            per_opp_h
                                .entry(rec.player_id)
                                .or_default()
                                .push(rec.hand_local_idx);
                        }
                        for (opp, mut h_list) in per_opp_h {
                            h_list.sort_unstable();
                            h_list.dedup();
                            if let Some(dst) = ev_by_opp.get_mut(&opp) {
                                for h_idx in h_list {
                                    if dst.len() >= max_ev {
                                        break;
                                    }
                                    dst.push(hands[h_idx as usize].hand_uid);
                                }
                                if dst.len() >= max_ev {
                                    remaining.remove(&opp);
                                }
                            }
                        }
                    } else {
                        let cancel_flag = AtomicBool::new(false);
                        let mut cancelled = false;
                        let mut ph_blk_buf: Vec<PlayerHandRec> = Vec::new();
                        let mut ph_comp_buf: Vec<u8> = Vec::new();
                        let mut cur_opp = u64::MAX;
                        let mut cur_opp_ev: (u32, Vec<(u32, u64)>) = (0, Vec::new());
                        let mut last_h_idx = u32::MAX;
                        let mut finished_opps: Vec<u64> = Vec::new();

                        let flush_ev = |cur_opp: u64,
                                        cur_opp_ev: &mut (u32, Vec<(u32, u64)>),
                                        ev_by_opp: &mut HashMap<u64, Vec<u64>>,
                                        finished_opps: &mut Vec<u64>| {
                            if cur_opp == u64::MAX || cur_opp_ev.1.is_empty() {
                                cur_opp_ev.0 = 0;
                                cur_opp_ev.1.clear();
                                return;
                            }
                            cur_opp_ev.1.sort_unstable_by_key(|x| x.0);
                            if let Some(dst) = ev_by_opp.get_mut(&cur_opp) {
                                for &(_, uid) in &cur_opp_ev.1 {
                                    if dst.len() >= max_ev {
                                        break;
                                    }
                                    dst.push(uid);
                                }
                                if dst.len() >= max_ev {
                                    finished_opps.push(cur_opp);
                                }
                            }
                            cur_opp_ev.0 = 0;
                            cur_opp_ev.1.clear();
                        };

                        let bulk_res = seg.for_each_player_block_bulk_cancellable(
                            Some(&cancel_flag),
                            &mut ph_blk_buf,
                            &mut ph_comp_buf,
                            |blk| {
                                if cancelled {
                                    return;
                                }
                                if is_cancelled() {
                                    cancel_flag.store(true, Ordering::Relaxed);
                                    cancelled = true;
                                    return;
                                }
                                for rec in blk {
                                    let h_idx_u = rec.hand_local_idx;
                                    let h_idx = h_idx_u as usize;
                                    if h_idx >= hands.len()
                                        || ((hand_bits[h_idx >> 6] >> (h_idx & 63)) & 1) == 0
                                    {
                                        continue;
                                    }
                                    let opp = rec.player_id;
                                    if opp == tid
                                        || !remaining.contains(&opp)
                                        || (has_tombstones
                                            && db.is_upload_tombstoned(rec.upload_id))
                                    {
                                        continue;
                                    }
                                    if opp != cur_opp {
                                        flush_ev(
                                            cur_opp,
                                            &mut cur_opp_ev,
                                            &mut ev_by_opp,
                                            &mut finished_opps,
                                        );
                                        cur_opp = opp;
                                    } else if h_idx_u == last_h_idx {
                                        continue;
                                    }
                                    last_h_idx = h_idx_u;
                                    let need = ev_by_opp
                                        .get(&opp)
                                        .map_or(0, |d| max_ev.saturating_sub(d.len()));
                                    if need > 0 {
                                        push_smallest_evidence(
                                            &mut cur_opp_ev,
                                            need,
                                            h_idx_u,
                                            hands[h_idx].hand_uid,
                                        );
                                    }
                                }
                            },
                        );
                        if cancelled
                            || matches!(bulk_res, Err(pd_storage::StorageError::Cancelled))
                        {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        bulk_res?;
                        flush_ev(
                            cur_opp,
                            &mut cur_opp_ev,
                            &mut ev_by_opp,
                            &mut finished_opps,
                        );
                        for opp in finished_opps {
                            remaining.remove(&opp);
                        }
                    }
                }
            }

            for e in &mut edges {
                let opp = if e.player_a_id == tid {
                    e.player_b_id
                } else {
                    e.player_a_id
                };
                if let Some(uids) = ev_by_opp.remove(&opp) {
                    e.evidence_hand_uids = uids;
                }
            }
        }
    }

    // Connected components over flagged edges
    let mut adj: HashMap<u64, Vec<(u64, u64)>> = HashMap::new();
    for e in &edges {
        adj.entry(e.player_a_id)
            .or_default()
            .push((e.player_b_id, e.shared_hands));
        adj.entry(e.player_b_id)
            .or_default()
            .push((e.player_a_id, e.shared_hands));
    }
    let mut visited = HashSet::new();
    let mut components = Vec::new();
    for &start in adj.keys() {
        if !visited.insert(start) {
            continue;
        }
        let mut stack = vec![start];
        let mut members = Vec::new();
        while let Some(u) = stack.pop() {
            members.push(u);
            if let Some(nbrs) = adj.get(&u) {
                for &(w, _) in nbrs {
                    if visited.insert(w) {
                        stack.push(w);
                    }
                }
            }
        }
        members.sort_by(|a, b| {
            player_totals
                .get(b)
                .unwrap_or(&0)
                .cmp(player_totals.get(a).unwrap_or(&0))
                .then_with(|| a.cmp(b))
        });
        let mset: HashSet<u64> = members.iter().copied().collect();
        let mut edge_count = 0usize;
        let mut total_shared = 0u64;
        for e in &edges {
            if mset.contains(&e.player_a_id) && mset.contains(&e.player_b_id) {
                edge_count += 1;
                total_shared += e.shared_hands;
            }
        }
        let member_names = members.iter().map(|&id| resolve_name(db, id)).collect();
        components.push(CoseatComponent {
            member_ids: members,
            member_names,
            edge_count,
            total_shared_hands: total_shared,
        });
    }
    components.sort_by(|a, b| {
        b.member_ids
            .len()
            .cmp(&a.member_ids.len())
            .then_with(|| b.total_shared_hands.cmp(&a.total_shared_hands))
    });

    Ok(CoseatReport {
        total_hands_scanned: total_hands,
        total_pairs_seen: pair_counts.len() + extra_nonqual_pairs_seen,
        edges,
        components,
        ratio_summary: HonestSummary::from_slice(&ratios),
    })
}

// ============================================================================
// 2. Account-Change Detector (Temporal Non-Overlap + 6-Component Similarity)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountChangeConfig {
    /// Minimum hands per account to consider (default 50).
    pub min_hands: u64,
    /// Maximum tolerated temporal overlap in seconds between old account's last hand and new account's first hand (default 86_400 = 1 day).
    pub max_overlap_secs: i64,
    /// Optional maximum transition gap in seconds (`new.first_ts - old.last_ts`; `None` = unbounded).
    pub max_gap_secs: Option<i64>,
    /// Minimum composite 6-component similarity in `[0, 1]` (default 0.70).
    pub min_similarity: f64,
    /// Minimum number of available similarity components (default 1).
    pub min_available_components: usize,
    #[serde(default)]
    pub room_filter: Option<Room>,
    #[serde(default)]
    pub similarity: SimilarityConfig,
    #[serde(default)]
    pub query: QueryFilter,
}

impl Default for AccountChangeConfig {
    fn default() -> Self {
        Self {
            min_hands: 50,
            max_overlap_secs: 86_400,
            max_gap_secs: None,
            min_similarity: 0.70,
            min_available_components: 1,
            room_filter: None,
            similarity: SimilarityConfig::default(),
            query: QueryFilter::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountChangeCandidate {
    pub old_player_id: u64,
    pub old_player_name: String,
    pub old_hands: u64,
    pub old_first_ts: i64,
    pub old_last_ts: i64,
    pub new_player_id: u64,
    pub new_player_name: String,
    pub new_hands: u64,
    pub new_first_ts: i64,
    pub new_last_ts: i64,
    /// `new_first_ts - old_last_ts` (positive = clean non-overlapping gap; negative = small overlap).
    pub gap_secs: i64,
    pub composite_similarity: f64,
    pub available_components: usize,
    pub component_scores: BTreeMap<String, Option<f64>>,
    pub evidence_old_hand_uids: Vec<u64>,
    pub evidence_new_hand_uids: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountChangeReport {
    pub players_evaluated: usize,
    pub temporal_pairs_checked: usize,
    pub candidates: Vec<AccountChangeCandidate>,
    pub similarity_summary: HonestSummary,
}

/// Detect potential account transitions (non-overlapping active windows + high 6-component similarity).
pub fn detect_account_changes(
    db: &Database,
    cfg: &AccountChangeConfig,
) -> Result<AccountChangeReport> {
    let players = db.list_players(cfg.room_filter, None, 1_000_000, 0)?;
    let eligible_ids: Vec<u64> = players
        .into_iter()
        .filter(|p| db.player_hand_count(p.player_id) >= cfg.min_hands)
        .map(|p| p.player_id)
        .collect();

    let fps: Vec<PlayerFingerprint> = extract_fingerprints_batch(db, &eligible_ids, &cfg.query)?
        .into_iter()
        .filter(|fp| {
            fp.hands >= cfg.min_hands
                && fp.first_timestamp_utc.is_some()
                && fp.last_timestamp_utc.is_some()
        })
        .collect();

    let mut temporal_pairs: Vec<(usize, usize, i64, i64, i64, i64, i64)> = Vec::new();
    for i in 0..fps.len() {
        for j in (i + 1)..fps.len() {
            let a = &fps[i];
            let b = &fps[j];
            let (a_first, a_last) = (a.first_timestamp_utc.unwrap(), a.last_timestamp_utc.unwrap());
            let (b_first, b_last) = (b.first_timestamp_utc.unwrap(), b.last_timestamp_utc.unwrap());

            // Orient chronologically so `old` ends before `new` starts (within tolerance)
            let (old_i, new_i, old_first, old_last, new_first, new_last) = if a_last <= b_last {
                (i, j, a_first, a_last, b_first, b_last)
            } else {
                (j, i, b_first, b_last, a_first, a_last)
            };

            let gap_secs = new_first - old_last;
            if gap_secs < -cfg.max_overlap_secs || old_first >= new_last {
                continue;
            }
            if let Some(max_gap) = cfg.max_gap_secs {
                if gap_secs > max_gap {
                    continue;
                }
            }
            temporal_pairs.push((old_i, new_i, old_first, old_last, new_first, new_last, gap_secs));
        }
    }

    let temporal_pairs_checked = temporal_pairs.len();
    let matched_pairs: Vec<_> = antifraud_pool().install(|| {
        temporal_pairs
            .into_par_iter()
            .filter_map(|(old_i, new_i, old_first, old_last, new_first, new_last, gap_secs)| {
                let old = &fps[old_i];
                let new = &fps[new_i];
                let rep = compare_players(old, new, &cfg.similarity);
                if rep.available_components < cfg.min_available_components {
                    return None;
                }
                let sim = rep.composite_similarity?;
                if sim < cfg.min_similarity {
                    return None;
                }
                let component_scores: BTreeMap<String, Option<f64>> = rep
                    .components
                    .iter()
                    .map(|c| (c.component.clone(), c.similarity))
                    .collect();
                Some((
                    old_i,
                    new_i,
                    old_first,
                    old_last,
                    new_first,
                    new_last,
                    gap_secs,
                    sim,
                    rep.available_components,
                    component_scores,
                ))
            })
            .collect()
    });

    let mut candidates = Vec::with_capacity(matched_pairs.len());
    let mut sims = Vec::with_capacity(matched_pairs.len());
    let sample_uids_map: HashMap<u64, Vec<u64>> = if matched_pairs.is_empty() {
        HashMap::new()
    } else {
        let mut ev_pids: Vec<u64> = Vec::with_capacity(matched_pairs.len() * 2);
        for &(old_i, new_i, ..) in &matched_pairs {
            ev_pids.push(fps[old_i].player_id);
            ev_pids.push(fps[new_i].player_id);
        }
        ev_pids.sort_unstable();
        ev_pids.dedup();
        collect_player_sample_uids_batch_ephemeral(db, &ev_pids, 5, &|| false)?
    };
    for (old_i, new_i, old_first, old_last, new_first, new_last, gap_secs, sim, avail, component_scores) in
        matched_pairs
    {
        let old = &fps[old_i];
        let new = &fps[new_i];
        sims.push(sim);
        let ev_old = sample_uids_map
            .get(&old.player_id)
            .cloned()
            .unwrap_or_default();
        let ev_new = sample_uids_map
            .get(&new.player_id)
            .cloned()
            .unwrap_or_default();

        candidates.push(AccountChangeCandidate {
            old_player_id: old.player_id,
            old_player_name: old.player_name.clone(),
            old_hands: old.hands,
            old_first_ts: old_first,
            old_last_ts: old_last,
            new_player_id: new.player_id,
            new_player_name: new.player_name.clone(),
            new_hands: new.hands,
            new_first_ts: new_first,
            new_last_ts: new_last,
            gap_secs,
            composite_similarity: sim,
            available_components: avail,
            component_scores,
            evidence_old_hand_uids: ev_old,
            evidence_new_hand_uids: ev_new,
        });
    }

    candidates.sort_by(|a, b| {
        b.composite_similarity
            .total_cmp(&a.composite_similarity)
            .then_with(|| a.gap_secs.abs().cmp(&b.gap_secs.abs()))
    });

    Ok(AccountChangeReport {
        players_evaluated: fps.len(),
        temporal_pairs_checked,
        candidates,
        similarity_summary: HonestSummary::from_slice(&sims),
    })
}

// ============================================================================
// 3. Chipdump & Softplay Detector (H2H Net / All-in EV & Aggression Anomaly)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ChipdumpSoftplayConfig {
    /// Minimum shared hands between a pair to evaluate (default 10).
    pub min_shared_hands: u64,
    /// Minimum H2H contested pots for chipdump evaluation (default 5).
    pub min_h2h_pots: u64,
    /// Minimum absolute net transfer Z-score to flag a chipdump candidate (default 2.5).
    pub min_chipdump_z: f64,
    /// Maximum softplay aggression ratio (`h2h_aggr / baseline_aggr`) to flag softplay (default 0.65).
    pub max_softplay_aggr_ratio: f64,
    /// Maximum evidence hand UIDs per candidate (default 20).
    pub max_evidence_hands: usize,
    /// Optional focus set of player IDs: when `Some`, evaluates H2H chipdump & softplay strictly
    /// for pairs among `focus_player_ids` using ephemeral per-player & per-block reads (0 OnceLock RAM).
    #[serde(default)]
    pub focus_player_ids: Option<Vec<u64>>,
    /// Optional 1-vs-DB target player ID: uses 2-pass CSR scanning (all hands of `target_player_id`,
    /// then DB-wide postflop baseline only for qualifying opponents).
    #[serde(default)]
    pub target_player_id: Option<u64>,
    #[serde(default)]
    pub query: QueryFilter,
}

impl Default for ChipdumpSoftplayConfig {
    fn default() -> Self {
        Self {
            min_shared_hands: 10,
            min_h2h_pots: 5,
            min_chipdump_z: 2.5,
            max_softplay_aggr_ratio: 0.65,
            max_evidence_hands: 20,
            focus_player_ids: None,
            target_player_id: None,
            query: QueryFilter::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChipdumpCandidate {
    pub donor_player_id: u64,
    pub donor_player_name: String,
    pub receiver_player_id: u64,
    pub receiver_player_name: String,
    pub shared_hands: u64,
    pub h2h_pots: u64,
    /// Total net BB transferred from donor to receiver in H2H pots (positive = receiver gained).
    pub net_transfer_bb: f64,
    /// All-in EV adjusted transfer in BB.
    pub ev_transfer_bb: f64,
    /// Mean BB per 100 H2H pots transferred.
    pub transfer_bb_per_100: Option<f64>,
    /// Per-hand std dev sigma of H2H pot transfers in BB.
    pub transfer_std_dev_bb: Option<f64>,
    pub z_score: Option<f64>,
    pub p_value_two_sided: Option<f64>,
    pub h2h_showdowns: u64,
    pub receiver_sd_wins: u64,
    pub evidence_hand_uids: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoftplayCandidate {
    pub player_a_id: u64,
    pub player_a_name: String,
    pub player_b_id: u64,
    pub player_b_name: String,
    pub shared_hands: u64,
    pub h2h_pots: u64,
    /// Pair H2H aggression rate (`postflop bet/raise / postflop decisions`) vs pooled baseline.
    pub h2h_aggr_pct: Option<f64>,
    pub baseline_aggr_pct: Option<f64>,
    pub aggr_ratio: Option<f64>,
    /// Share of H2H postflop pots that checked down to showdown without postflop betting.
    pub checkdown_pct: Option<f64>,
    pub h2h_saw_flop_pct: Option<f64>,
    pub evidence_hand_uids: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChipdumpSoftplayReport {
    pub hands_scanned: u64,
    pub pairs_evaluated: usize,
    pub chipdump_candidates: Vec<ChipdumpCandidate>,
    pub softplay_candidates: Vec<SoftplayCandidate>,
    pub chipdump_z_summary: HonestSummary,
    pub softplay_ratio_summary: HonestSummary,
}

#[derive(Default)]
struct PairH2hAcc {
    shared_hands: u64,
    h2h_pots: u64,
    h2h_saw_flop: u64,
    h2h_checkdowns: u64,
    h2h_showdowns: u64,
    /// Showdowns won by `pa` (smaller `player_id`).
    a_sd_wins: u64,
    /// Per-H2H-pot net transfer `net_bb(pb) - net_bb(pa)` divided by 2 (positive = B won from A).
    transfers_bb: Vec<f64>,
    ev_transfer_bb_sum: f64,
    h2h_post_aggr: u64,
    h2h_post_decs: u64,
    /// Top evidence hands sorted by `|transfer_bb|`.
    swing_hands: Vec<(f64, u64)>,
    soft_hands: Vec<u64>,
}

#[derive(Default)]
struct PlayerPostBase {
    post_aggr: u64,
    post_decs: u64,
}

#[derive(Default)]
struct ChipdumpSegAcc {
    hands_scanned: u64,
    pair_acc: HashMap<(u64, u64), PairH2hAcc>,
    base_post: HashMap<u64, PlayerPostBase>,
}

/// Evaluate postflop decision counts & aggression flags from one hand's event slice.
#[inline]
fn count_postflop_events(events: &[EventV2Rec]) -> (bool, [u64; 16], [u64; 16]) {
    let mut post_bet_or_raise_seen = false;
    let mut seat_post_aggr = [0u64; 16];
    let mut seat_post_decs = [0u64; 16];
    for ev in events {
        let st = Street::from_u8(ev.street);
        if matches!(st, Street::Flop | Street::Turn | Street::River) {
            let act = ActionKind::from_u8(ev.action);
            if act.is_decision() && (ev.actor_seat as usize) < 16 {
                let s = ev.actor_seat as usize;
                seat_post_decs[s] += 1;
                if matches!(act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn) {
                    seat_post_aggr[s] += 1;
                    post_bet_or_raise_seen = true;
                }
            }
        }
    }
    (post_bet_or_raise_seen, seat_post_aggr, seat_post_decs)
}

/// Identify strict 2-player contested H2H pot from the full seated player list of a hand.
#[inline]
fn identify_h2h_pair(hand: &HandRec, players: &[PlayerHandRec]) -> Option<(PlayerHandRec, PlayerHandRec)> {
    let mut vpip_cnt = 0usize;
    let mut v0: Option<PlayerHandRec> = None;
    let mut v1: Option<PlayerHandRec> = None;
    let mut cont_cnt = 0usize;
    let mut c0: Option<PlayerHandRec> = None;
    let mut c1: Option<PlayerHandRec> = None;

    for &p in players {
        if (p.preflop_flags & (pf_flags::VPIP | pf_flags::SAW_FLOP)) != 0 {
            if vpip_cnt == 0 {
                v0 = Some(p);
            } else if vpip_cnt == 1 {
                v1 = Some(p);
            }
            vpip_cnt += 1;
        }
        if (p.preflop_flags & (pf_flags::VPIP | pf_flags::SAW_FLOP | pf_flags::WENT_TO_SD)) != 0
            || p.net_units != 0
        {
            if cont_cnt == 0 {
                c0 = Some(p);
            } else if cont_cnt == 1 {
                c1 = Some(p);
            }
            cont_cnt += 1;
        }
    }
    if vpip_cnt == 2 {
        Some((v0.unwrap(), v1.unwrap()))
    } else if cont_cnt == 2 && hand.n_players == 2 {
        Some((c0.unwrap(), c1.unwrap()))
    } else {
        None
    }
}

#[inline]
fn record_h2h_pot(
    acc: &mut ChipdumpSegAcc,
    hand: &HandRec,
    p1: &PlayerHandRec,
    p2: &PlayerHandRec,
    post_bet_or_raise_seen: bool,
    seat_post_aggr: &[u64; 16],
    seat_post_decs: &[u64; 16],
    max_evidence_hands: usize,
) {
    if p1.player_id == p2.player_id {
        return;
    }
    let (pa_rec, pb_rec) = if p1.player_id < p2.player_id {
        (p1, p2)
    } else {
        (p2, p1)
    };
    let bb = hand.bb_units.max(1) as f64;
    let pair = acc
        .pair_acc
        .entry((pa_rec.player_id, pb_rec.player_id))
        .or_default();
    pair.h2h_pots += 1;

    let both_flop = ((pa_rec.preflop_flags & pf_flags::SAW_FLOP) != 0)
        && ((pb_rec.preflop_flags & pf_flags::SAW_FLOP) != 0);
    let both_sd = ((pa_rec.preflop_flags & pf_flags::WENT_TO_SD) != 0)
        && ((pb_rec.preflop_flags & pf_flags::WENT_TO_SD) != 0);
    if both_flop {
        pair.h2h_saw_flop += 1;
        if !post_bet_or_raise_seen && both_sd {
            pair.h2h_checkdowns += 1;
            if pair.soft_hands.len() < max_evidence_hands {
                pair.soft_hands.push(hand.hand_uid);
            }
        }
    }
    if both_sd {
        pair.h2h_showdowns += 1;
        if (pa_rec.preflop_flags & pf_flags::WON_AT_SD) != 0
            && (pb_rec.preflop_flags & pf_flags::WON_AT_SD) == 0
        {
            pair.a_sd_wins += 1;
        }
    }

    // Signed net BB flow from A to B: positive means B gained at A's expense
    let net_a = (pa_rec.net_units as f64) / bb;
    let net_b = (pb_rec.net_units as f64) / bb;
    let ev_a = (pa_rec.ev_net_units as f64) / bb;
    let ev_b = (pb_rec.ev_net_units as f64) / bb;
    let flow_b = 0.5 * (net_b - net_a);
    let ev_flow_b = 0.5 * (ev_b - ev_a);
    pair.transfers_bb.push(flow_b);
    pair.ev_transfer_bb_sum += ev_flow_b;

    let sa = pa_rec.seat_idx as usize;
    let sb = pb_rec.seat_idx as usize;
    if sa < 16 && sb < 16 {
        pair.h2h_post_aggr += seat_post_aggr[sa] + seat_post_aggr[sb];
        pair.h2h_post_decs += seat_post_decs[sa] + seat_post_decs[sb];
    }

    pair.swing_hands.push((flow_b.abs(), hand.hand_uid));
}

/// Detect potential chipdumping (extreme H2H net & EV transfer) and softplay (suppressed H2H aggression/checkdowns).
/// Runs lock-free and parallel across segments with bounded ephemeral RAM (zero LRU thrash / OnceLock leak).
pub fn detect_chipdump_softplay(
    db: &Database,
    cfg: &ChipdumpSoftplayConfig,
) -> Result<ChipdumpSoftplayReport> {
    detect_chipdump_softplay_cancellable(db, cfg, &|| false)
}

/// Cancellable variant of [`detect_chipdump_softplay`].
pub fn detect_chipdump_softplay_cancellable(
    db: &Database,
    cfg: &ChipdumpSoftplayConfig,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<ChipdumpSoftplayReport> {
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    let compiled = cfg.query.compile(&Subject::AllPlayers);
    let focus_ids: Option<Vec<u64>> = cfg.focus_player_ids.as_ref().map(|ids| {
        let mut v = ids.clone();
        v.sort_unstable();
        v.dedup();
        v
    });
    let target_id = cfg.target_player_id.filter(|&id| id != 0);
    if target_id.is_none() && focus_ids.as_ref().is_some_and(|v| v.len() < 2) {
        return Ok(ChipdumpSoftplayReport {
            hands_scanned: 0,
            pairs_evaluated: 0,
            chipdump_candidates: Vec::new(),
            softplay_candidates: Vec::new(),
            chipdump_z_summary: HonestSummary::default(),
            softplay_ratio_summary: HonestSummary::default(),
        });
    }
    let focus_set: Option<HashSet<u64>> = focus_ids
        .as_ref()
        .map(|v| v.iter().copied().collect());

    let focus_members: Option<Vec<(u64, Option<i64>, Option<i64>)>> = focus_ids
        .as_ref()
        .map(|v| v.iter().map(|&pid| (pid, None, None)).collect());

    let has_tombstones = db.has_tombstoned_uploads();
    let candidate_segs: Vec<&SegmentReader> = db
        .segments()
        .iter()
        .filter(|seg| {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
                return false;
            }
            compiled.segment_may_match(hdr)
        })
        .collect();

    let seg_accs: Vec<ChipdumpSegAcc> = antifraud_pool().install(|| {
        candidate_segs
            .par_iter()
            .map(|seg| -> Result<ChipdumpSegAcc> {
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let mut acc = ChipdumpSegAcc::default();
                let hands = seg.hands();
                if hands.is_empty() {
                    return Ok(acc);
                }
                let sidecar = AntifraudSidecarView::open(seg, false, false);
                let sidecar_seats_safe = sidecar
                    .as_ref()
                    .is_some_and(|sc| !has_tombstones || !sc.has_mixed_uploads());
                let mut ev_cursor = EventSuperchunkCursor::new(seg);

                // 1-vs-DB CSR fast path: scan ONLY segments & hands where `target_id` is seated.
                if let Some(tid) = target_id {
                    if seg.player_csr_entry(tid).is_none() {
                        return Ok(acc);
                    }
                    let recs = seg.read_player_hands_ephemeral(tid)?;
                    let mut tid_recs: Vec<PlayerHandRec> = Vec::with_capacity(recs.len());
                    for (rec_idx, rec) in recs.into_iter().enumerate() {
                        if (rec_idx & 0xFF) == 0 && is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        if has_tombstones && db.is_upload_tombstoned(rec.upload_id) {
                            continue;
                        }
                        let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                            continue;
                        };
                        if (has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                            || hand.n_players < 2
                        {
                            continue;
                        }
                        if !compiled.matches_hand(hand, &rec) {
                            continue;
                        }
                        tid_recs.push(rec);
                    }
                    if tid_recs.is_empty() {
                        return Ok(acc);
                    }
                    tid_recs.sort_unstable_by_key(|r| r.hand_local_idx);
                    tid_recs.dedup_by_key(|r| r.hand_local_idx);

                    let mut seats_per_hand: Option<Vec<Vec<PlayerHandRec>>> =
                        if !sidecar_seats_safe && tid_recs.len() > 2 {
                            let mut hand_to_slot = vec![u32::MAX; hands.len()];
                            for (slot, r) in tid_recs.iter().enumerate() {
                                hand_to_slot[r.hand_local_idx as usize] = slot as u32;
                            }
                            let mut per_hand: Vec<Vec<PlayerHandRec>> =
                                vec![Vec::new(); tid_recs.len()];
                            let cancel_flag = AtomicBool::new(false);
                            let mut cancelled = false;
                            let mut ph_blk_buf: Vec<PlayerHandRec> = Vec::new();
                            let mut ph_comp_buf: Vec<u8> = Vec::new();
                            let bulk_res = seg.for_each_player_block_bulk_cancellable(
                                Some(&cancel_flag),
                                &mut ph_blk_buf,
                                &mut ph_comp_buf,
                                |blk| {
                                    if cancelled {
                                        return;
                                    }
                                    if is_cancelled() {
                                        cancel_flag.store(true, Ordering::Relaxed);
                                        cancelled = true;
                                        return;
                                    }
                                    for rec in blk {
                                        let h_idx = rec.hand_local_idx as usize;
                                        if h_idx >= hand_to_slot.len() {
                                            continue;
                                        }
                                        let slot = hand_to_slot[h_idx];
                                        if slot == u32::MAX
                                            || (has_tombstones
                                                && db.is_upload_tombstoned(rec.upload_id))
                                        {
                                            continue;
                                        }
                                        per_hand[slot as usize].push(*rec);
                                    }
                                },
                            );
                            if cancelled
                                || matches!(bulk_res, Err(pd_storage::StorageError::Cancelled))
                            {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            bulk_res?;
                            for seats in &mut per_hand {
                                if seats.len() > 1 {
                                    seats.sort_unstable_by_key(|r| r.seat_idx);
                                }
                            }
                            Some(per_hand)
                        } else {
                            None
                        };

                    let last_b_idx = tid_recs
                        .last()
                        .map(|r| seg.event_block_for_hand_idx(r.hand_local_idx))
                        .unwrap_or(0);
                    let mut hp_blk_cache: HashMap<(u32, usize), Vec<PlayerHandRec>> = HashMap::new();
                    let mut seats_buf: Vec<PlayerHandRec> = Vec::with_capacity(10);
                    let mut opp_pids: Vec<u64> = Vec::with_capacity(10);

                    for (idx_pos, tid_rec) in tid_recs.iter().enumerate() {
                        if (idx_pos & 0xFF) == 0 && is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        let h_idx = tid_rec.hand_local_idx;
                        let hand = &hands[h_idx as usize];
                        let seats_slice: &[PlayerHandRec] = if sidecar_seats_safe
                            && sidecar
                                .as_ref()
                                .is_some_and(|sc| sc.fill_hand_seats(hand, h_idx as usize, &mut seats_buf))
                        {
                            &seats_buf
                        } else if let Some(ref mut per_hand) = seats_per_hand {
                            &per_hand[idx_pos]
                        } else {
                            seats_buf.clear();
                            for p in seg.hand_players_ephemeral_cached(h_idx, &mut hp_blk_cache) {
                                if !(has_tombstones && db.is_upload_tombstoned(p.upload_id)) {
                                    seats_buf.push(p);
                                }
                            }
                            &seats_buf
                        };
                        if seats_slice.len() < 2 {
                            continue;
                        }
                        acc.hands_scanned += 1;

                        let any_saw_flop = seats_slice
                            .iter()
                            .any(|p| (p.preflop_flags & pf_flags::SAW_FLOP) != 0);

                        let (post_bet_or_raise_seen, seat_post_aggr, seat_post_decs) =
                            if any_saw_flop && hand.event_count > 0 {
                                if let Some(res) = sidecar
                                    .as_ref()
                                    .and_then(|sc| sc.count_postflop_events_for_hand(h_idx as usize))
                                {
                                    res
                                } else {
                                    let remaining_after = tid_recs.len().saturating_sub(idx_pos + 1);
                                    let ev_slice = ev_cursor.read_for_hand(
                                        hand,
                                        h_idx,
                                        remaining_after,
                                        last_b_idx,
                                        is_cancelled,
                                    )?;
                                    count_postflop_events(ev_slice)
                                }
                            } else {
                                (false, [0u64; 16], [0u64; 16])
                            };

                        if any_saw_flop {
                            for p in seats_slice {
                                if p.player_id == tid {
                                    let s = p.seat_idx as usize;
                                    if s < 16 && seat_post_decs[s] > 0 {
                                        let b = acc.base_post.entry(tid).or_default();
                                        b.post_aggr += seat_post_aggr[s];
                                        b.post_decs += seat_post_decs[s];
                                    }
                                }
                            }
                        }

                        opp_pids.clear();
                        for p in seats_slice {
                            if p.player_id == tid {
                                continue;
                            }
                            if let Some(ref fset) = focus_set {
                                if !fset.contains(&p.player_id) {
                                    continue;
                                }
                            }
                            opp_pids.push(p.player_id);
                        }
                        opp_pids.sort_unstable();
                        opp_pids.dedup();
                        for &opp in &opp_pids {
                            acc.pair_acc
                                .entry(ordered_pair(tid, opp))
                                .or_default()
                                .shared_hands += 1;
                        }

                        if let Some((p1, p2)) = identify_h2h_pair(hand, seats_slice) {
                            let involves_tid = p1.player_id == tid || p2.player_id == tid;
                            if involves_tid && p1.player_id != p2.player_id {
                                let opp = if p1.player_id == tid {
                                    p2.player_id
                                } else {
                                    p1.player_id
                                };
                                if focus_set.as_ref().is_none_or(|fset| fset.contains(&opp)) {
                                    record_h2h_pot(
                                        &mut acc,
                                        hand,
                                        &p1,
                                        &p2,
                                        post_bet_or_raise_seen,
                                        &seat_post_aggr,
                                        &seat_post_decs,
                                        cfg.max_evidence_hands,
                                    );
                                }
                            }
                        }
                    }
                    return Ok(acc);
                }

                // Fast focused path: touch ONLY segments containing focus players,
                // read ONLY focus players' CSR slices in one multi-player pass, and stream
                // 64-block event superchunks ONLY where a focus player saw a flop.
                if let Some(ref f_ids) = focus_ids {
                    let fset = focus_set.as_ref().unwrap();
                    let f_members = focus_members.as_ref().unwrap();
                    let cancel_flag = AtomicBool::new(false);
                    let mut focus_recs: Vec<PlayerHandRec> = if f_ids.len() <= 256 {
                        read_multi_player_hands_polled(
                            seg,
                            f_members,
                            0,
                            is_cancelled,
                            |rec, _, _| {
                                if db.is_upload_tombstoned(rec.upload_id) {
                                    return false;
                                }
                                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                    return false;
                                };
                                !db.is_upload_tombstoned(hand.upload_id)
                                    && hand.n_players >= 2
                                    && compiled.matches_hand(hand, rec)
                            },
                        )?
                    } else {
                        let mut recs_out = Vec::new();
                        let mut cancelled = false;
                        let mut ph_blk_buf: Vec<PlayerHandRec> = Vec::new();
                        let mut ph_comp_buf: Vec<u8> = Vec::new();
                        let bulk_res = seg.for_each_player_block_bulk_cancellable(
                            Some(&cancel_flag),
                            &mut ph_blk_buf,
                            &mut ph_comp_buf,
                            |blk| {
                                if cancelled {
                                    return;
                                }
                                if is_cancelled() {
                                    cancel_flag.store(true, Ordering::Relaxed);
                                    cancelled = true;
                                    return;
                                }
                                for rec in blk {
                                    if !fset.contains(&rec.player_id)
                                        || db.is_upload_tombstoned(rec.upload_id)
                                    {
                                        continue;
                                    }
                                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                        continue;
                                    };
                                    if db.is_upload_tombstoned(hand.upload_id)
                                        || hand.n_players < 2
                                        || !compiled.matches_hand(hand, rec)
                                    {
                                        continue;
                                    }
                                    recs_out.push(*rec);
                                }
                            },
                        );
                        if cancelled || matches!(bulk_res, Err(pd_storage::StorageError::Cancelled))
                        {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        bulk_res?;
                        recs_out
                    };
                    if focus_recs.is_empty() {
                        return Ok(acc);
                    }
                    focus_recs.sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));

                    // Collect multiway candidate hands where >= 2 focus players entered pot at a 3+ player table.
                    // If > 16 such hands in this segment, gather ONLY their seats in one bulk pass (bounded RAM).
                    let mut mw_hands: Vec<u32> = Vec::new();
                    {
                        let mut i = 0usize;
                        while i < focus_recs.len() {
                            let h_idx = focus_recs[i].hand_local_idx;
                            let start = i;
                            i += 1;
                            while i < focus_recs.len() && focus_recs[i].hand_local_idx == h_idx {
                                i += 1;
                            }
                            let grp = &focus_recs[start..i];
                            if grp.len() >= 2 {
                                let hand = &hands[h_idx as usize];
                                if (hand.n_players as usize) > grp.len() {
                                    let active_focus = grp
                                        .iter()
                                        .filter(|p| {
                                            (p.preflop_flags & (pf_flags::VPIP | pf_flags::SAW_FLOP))
                                                != 0
                                        })
                                        .count();
                                    if active_focus == 2 {
                                        mw_hands.push(h_idx);
                                    }
                                }
                            }
                        }
                    }
                    let mw_seats_map: Option<HashMap<u32, Vec<PlayerHandRec>>> =
                        if !sidecar_seats_safe && mw_hands.len() > 16 {
                            let mut hand_to_mw_slot = vec![u32::MAX; hands.len()];
                            for (slot, &h_idx) in mw_hands.iter().enumerate() {
                                hand_to_mw_slot[h_idx as usize] = slot as u32;
                            }
                            let mut per_mw: Vec<Vec<PlayerHandRec>> =
                                vec![Vec::new(); mw_hands.len()];
                            let mut cancelled = false;
                            let mut ph_blk_buf: Vec<PlayerHandRec> = Vec::new();
                            let mut ph_comp_buf: Vec<u8> = Vec::new();
                            let bulk_res = seg.for_each_player_block_bulk_cancellable(
                                Some(&cancel_flag),
                                &mut ph_blk_buf,
                                &mut ph_comp_buf,
                                |blk| {
                                    if cancelled {
                                        return;
                                    }
                                    if is_cancelled() {
                                        cancel_flag.store(true, Ordering::Relaxed);
                                        cancelled = true;
                                        return;
                                    }
                                    for rec in blk {
                                        let h_idx = rec.hand_local_idx as usize;
                                        if h_idx >= hand_to_mw_slot.len() {
                                            continue;
                                        }
                                        let slot = hand_to_mw_slot[h_idx];
                                        if slot != u32::MAX
                                            && !(has_tombstones
                                                && db.is_upload_tombstoned(rec.upload_id))
                                        {
                                            per_mw[slot as usize].push(*rec);
                                        }
                                    }
                                },
                            );
                            if cancelled
                                || matches!(bulk_res, Err(pd_storage::StorageError::Cancelled))
                            {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            bulk_res?;
                            let mut map = HashMap::with_capacity(mw_hands.len());
                            for (h_idx, mut seats) in mw_hands.into_iter().zip(per_mw.into_iter()) {
                                if seats.len() > 1 {
                                    seats.sort_unstable_by_key(|r| r.seat_idx);
                                }
                                map.insert(h_idx, seats);
                            }
                            Some(map)
                        } else {
                            None
                        };

                    let last_b_idx = focus_recs
                        .last()
                        .map(|r| seg.event_block_for_hand_idx(r.hand_local_idx))
                        .unwrap_or(0);
                    let mut hp_blk_cache: HashMap<(u32, usize), Vec<PlayerHandRec>> = HashMap::new();
                    let mut full_seats_buf: Vec<PlayerHandRec> = Vec::with_capacity(10);

                    let mut group_idx = 0usize;
                    let mut i = 0usize;
                    while i < focus_recs.len() {
                        if (group_idx & 0xFF) == 0 && is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        group_idx += 1;
                        let h_idx = focus_recs[i].hand_local_idx;
                        let start = i;
                        i += 1;
                        while i < focus_recs.len() && focus_recs[i].hand_local_idx == h_idx {
                            i += 1;
                        }
                        let grp = &focus_recs[start..i];
                        let hand = &hands[h_idx as usize];
                        acc.hands_scanned += 1;

                        let any_saw_flop = grp
                            .iter()
                            .any(|p| (p.preflop_flags & pf_flags::SAW_FLOP) != 0);

                        let (post_bet_or_raise_seen, seat_post_aggr, seat_post_decs) =
                            if any_saw_flop && hand.event_count > 0 {
                                if let Some(res) = sidecar
                                    .as_ref()
                                    .and_then(|sc| sc.count_postflop_events_for_hand(h_idx as usize))
                                {
                                    res
                                } else {
                                    let remaining_after = focus_recs.len().saturating_sub(i);
                                    let ev_slice = ev_cursor.read_for_hand(
                                        hand,
                                        h_idx,
                                        remaining_after,
                                        last_b_idx,
                                        is_cancelled,
                                    )?;
                                    count_postflop_events(ev_slice)
                                }
                            } else {
                                (false, [0u64; 16], [0u64; 16])
                            };

                        if any_saw_flop {
                            for p in grp {
                                let s = p.seat_idx as usize;
                                if s < 16 && seat_post_decs[s] > 0 {
                                    let b = acc.base_post.entry(p.player_id).or_default();
                                    b.post_aggr += seat_post_aggr[s];
                                    b.post_decs += seat_post_decs[s];
                                }
                            }
                        }

                        if grp.len() >= 2 {
                            for a in 0..grp.len() {
                                for b in (a + 1)..grp.len() {
                                    let pa = grp[a].player_id;
                                    let pb = grp[b].player_id;
                                    if pa != pb {
                                        acc.pair_acc
                                            .entry(ordered_pair(pa, pb))
                                            .or_default()
                                            .shared_hands += 1;
                                    }
                                }
                            }

                            let focus_vpip_cnt = grp
                                .iter()
                                .filter(|p| {
                                    (p.preflop_flags & (pf_flags::VPIP | pf_flags::SAW_FLOP)) != 0
                                })
                                .count();
                            let h2h_pair = if (hand.n_players as usize) <= grp.len() {
                                identify_h2h_pair(hand, grp)
                            } else if focus_vpip_cnt == 2 {
                                // Verify against full table seats so a 3-way pot with a non-focus player is never misclassified as H2H!
                                let seats_slice: &[PlayerHandRec] = if sidecar_seats_safe
                                    && sidecar.as_ref().is_some_and(|sc| {
                                        sc.fill_hand_seats(hand, h_idx as usize, &mut full_seats_buf)
                                    }) {
                                    &full_seats_buf
                                } else if let Some(ref map) = mw_seats_map {
                                    map.get(&h_idx).map(Vec::as_slice).unwrap_or(&[])
                                } else {
                                    full_seats_buf.clear();
                                    for p in
                                        seg.hand_players_ephemeral_cached(h_idx, &mut hp_blk_cache)
                                    {
                                        if !(has_tombstones && db.is_upload_tombstoned(p.upload_id))
                                        {
                                            full_seats_buf.push(p);
                                        }
                                    }
                                    &full_seats_buf
                                };
                                identify_h2h_pair(hand, seats_slice)
                                    .filter(|(p1, p2)| {
                                        fset.contains(&p1.player_id) && fset.contains(&p2.player_id)
                                    })
                            } else {
                                None
                            };

                            if let Some((p1, p2)) = h2h_pair {
                                record_h2h_pot(
                                    &mut acc,
                                    hand,
                                    &p1,
                                    &p2,
                                    post_bet_or_raise_seen,
                                    &seat_post_aggr,
                                    &seat_post_decs,
                                    cfg.max_evidence_hands,
                                );
                            }
                        }
                    }
                    return Ok(acc);
                }

                // Full-DB ephemeral scan: decode `player_hands.zst` ONCE per segment + 64-block
                // event superchunks (only blocks where a hand saw a flop). 0 OnceLock RAM!
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let all_ph = seg.read_all_player_hands_ephemeral()?;
                let hp_idx = seg.hand_players_index();
                let fallback_groups = if hp_idx.is_none() {
                    Some(build_hand_groups_fallback(hands.len(), &all_ph))
                } else {
                    None
                };

                let last_b_idx = seg.event_block_count().saturating_sub(1);
                let mut seats_buf: Vec<PlayerHandRec> = Vec::with_capacity(10);

                for (local_idx, hand) in hands.iter().enumerate() {
                    if (local_idx & 0xFF) == 0 && is_cancelled() {
                        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                    }
                    if db.is_upload_tombstoned(hand.upload_id) {
                        continue;
                    }
                    let pos_slice: &[u32] = if let Some((offsets, positions)) = hp_idx {
                        let s = offsets[local_idx] as usize;
                        let e = offsets[local_idx + 1] as usize;
                        positions.get(s..e).unwrap_or(&[])
                    } else {
                        fallback_groups
                            .as_ref()
                            .and_then(|g| g.get(local_idx))
                            .map(Vec::as_slice)
                            .unwrap_or(&[])
                    };
                    if pos_slice.len() < 2 {
                        continue;
                    }
                    seats_buf.clear();
                    for &pos in pos_slice {
                        if let Some(&r) = all_ph.get(pos as usize) {
                            if !db.is_upload_tombstoned(r.upload_id) {
                                seats_buf.push(r);
                            }
                        }
                    }
                    if seats_buf.len() < 2 || !compiled.matches_hand(hand, &seats_buf[0]) {
                        continue;
                    }
                    acc.hands_scanned += 1;

                    let any_saw_flop = seats_buf
                        .iter()
                        .any(|p| (p.preflop_flags & pf_flags::SAW_FLOP) != 0);

                    let (post_bet_or_raise_seen, seat_post_aggr, seat_post_decs) =
                        if any_saw_flop && hand.event_count > 0 {
                            let remaining_after = hands.len().saturating_sub(local_idx + 1);
                            let ev_slice = ev_cursor.read_for_hand(
                                hand,
                                local_idx as u32,
                                remaining_after,
                                last_b_idx,
                                is_cancelled,
                            )?;
                            count_postflop_events(ev_slice)
                        } else {
                            (false, [0u64; 16], [0u64; 16])
                        };

                    if any_saw_flop {
                        for p in &seats_buf {
                            let s = p.seat_idx as usize;
                            if s < 16 && seat_post_decs[s] > 0 {
                                let b = acc.base_post.entry(p.player_id).or_default();
                                b.post_aggr += seat_post_aggr[s];
                                b.post_decs += seat_post_decs[s];
                            }
                        }
                    }

                    for a in 0..seats_buf.len() {
                        for b in (a + 1)..seats_buf.len() {
                            let pa = seats_buf[a].player_id;
                            let pb = seats_buf[b].player_id;
                            if pa != pb {
                                acc.pair_acc
                                    .entry(ordered_pair(pa, pb))
                                    .or_default()
                                    .shared_hands += 1;
                            }
                        }
                    }

                    if let Some((p1, p2)) = identify_h2h_pair(hand, &seats_buf) {
                        record_h2h_pot(
                            &mut acc,
                            hand,
                            &p1,
                            &p2,
                            post_bet_or_raise_seen,
                            &seat_post_aggr,
                            &seat_post_decs,
                            cfg.max_evidence_hands,
                        );
                    }
                }

                Ok(acc)
            })
            .collect::<Result<Vec<_>>>()
    })?;

    let mut hands_scanned = 0u64;
    let mut pair_acc: HashMap<(u64, u64), PairH2hAcc> = HashMap::new();
    let mut base_post: HashMap<u64, PlayerPostBase> = HashMap::new();

    for part in seg_accs {
        hands_scanned += part.hands_scanned;
        for (pid, bp) in part.base_post {
            let dst = base_post.entry(pid).or_default();
            dst.post_aggr += bp.post_aggr;
            dst.post_decs += bp.post_decs;
        }
        for (pair_key, src) in part.pair_acc {
            let dst = pair_acc.entry(pair_key).or_default();
            dst.shared_hands += src.shared_hands;
            dst.h2h_pots += src.h2h_pots;
            dst.h2h_saw_flop += src.h2h_saw_flop;
            dst.h2h_checkdowns += src.h2h_checkdowns;
            dst.h2h_showdowns += src.h2h_showdowns;
            dst.a_sd_wins += src.a_sd_wins;
            dst.transfers_bb.extend(src.transfers_bb);
            dst.ev_transfer_bb_sum += src.ev_transfer_bb_sum;
            dst.h2h_post_aggr += src.h2h_post_aggr;
            dst.h2h_post_decs += src.h2h_post_decs;
            dst.swing_hands.extend(src.swing_hands);
            if dst.soft_hands.len() < cfg.max_evidence_hands {
                let rem = cfg.max_evidence_hands - dst.soft_hands.len();
                dst.soft_hands.extend(src.soft_hands.into_iter().take(rem));
            }
        }
    }

    // Pass 2 (1-vs-DB CSR path): compute DB-wide baseline postflop aggression for qualifying opponents.
    if let Some(tid) = target_id {
        let mut qualifying_opps: Vec<u64> = pair_acc
            .iter()
            .filter(|&(&(pa, pb), acc)| {
                acc.shared_hands >= cfg.min_shared_hands
                    && acc.h2h_pots >= cfg.min_h2h_pots
                    && acc.h2h_post_decs >= 4
                    && (pa == tid || pb == tid)
            })
            .map(|(&(pa, pb), _)| if pa == tid { pb } else { pa })
            .filter(|&opp| opp != tid)
            .collect();
        qualifying_opps.sort_unstable();
        qualifying_opps.dedup();

        if !qualifying_opps.is_empty() {
            let opp_set: HashSet<u64> = qualifying_opps.iter().copied().collect();
            let opp_members: Vec<(u64, Option<i64>, Option<i64>)> =
                qualifying_opps.iter().map(|&opp| (opp, None, None)).collect();
            let opp_parts: Vec<HashMap<u64, PlayerPostBase>> = antifraud_pool().install(|| {
                candidate_segs
                    .par_iter()
                    .map(|seg| -> Result<HashMap<u64, PlayerPostBase>> {
                        if is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        let mut bp: HashMap<u64, PlayerPostBase> = HashMap::new();
                        let hands = seg.hands();
                        if hands.is_empty() {
                            return Ok(bp);
                        }
                        let cancel_flag = AtomicBool::new(false);
                        let use_csr_multi = if qualifying_opps.len() <= 32 {
                            true
                        } else if qualifying_opps.len() <= 256 {
                            let present = qualifying_opps
                                .iter()
                                .filter(|&&opp| seg.player_csr_entry(opp).is_some())
                                .count();
                            if present == 0 {
                                return Ok(bp);
                            }
                            present <= 24
                        } else {
                            false
                        };

                        let mut opp_entries: Vec<(u32, u64, u8)> = Vec::new();
                        if use_csr_multi {
                            let recs = read_multi_player_hands_polled(
                                seg,
                                &opp_members,
                                pf_flags::SAW_FLOP,
                                is_cancelled,
                                |rec, _, _| {
                                    if db.is_upload_tombstoned(rec.upload_id) {
                                        return false;
                                    }
                                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                        return false;
                                    };
                                    !db.is_upload_tombstoned(hand.upload_id)
                                        && hand.n_players >= 2
                                        && hand.event_count > 0
                                        && compiled.matches_hand(hand, rec)
                                },
                            )?;
                            opp_entries.reserve(recs.len());
                            for rec in recs {
                                opp_entries.push((rec.hand_local_idx, rec.player_id, rec.seat_idx));
                            }
                        } else {
                            let mut cancelled = false;
                            let mut ph_blk_buf: Vec<PlayerHandRec> = Vec::new();
                            let mut ph_comp_buf: Vec<u8> = Vec::new();
                            let bulk_res = seg.for_each_player_block_bulk_cancellable(
                                Some(&cancel_flag),
                                &mut ph_blk_buf,
                                &mut ph_comp_buf,
                                |blk| {
                                    if cancelled {
                                        return;
                                    }
                                    if is_cancelled() {
                                        cancel_flag.store(true, Ordering::Relaxed);
                                        cancelled = true;
                                        return;
                                    }
                                    for rec in blk {
                                        if (rec.preflop_flags & pf_flags::SAW_FLOP) == 0
                                            || !opp_set.contains(&rec.player_id)
                                            || db.is_upload_tombstoned(rec.upload_id)
                                        {
                                            continue;
                                        }
                                        let Some(hand) = hands.get(rec.hand_local_idx as usize)
                                        else {
                                            continue;
                                        };
                                        if db.is_upload_tombstoned(hand.upload_id)
                                            || hand.n_players < 2
                                            || hand.event_count == 0
                                            || !compiled.matches_hand(hand, rec)
                                        {
                                            continue;
                                        }
                                        opp_entries.push((
                                            rec.hand_local_idx,
                                            rec.player_id,
                                            rec.seat_idx,
                                        ));
                                    }
                                },
                            );
                            if cancelled
                                || matches!(bulk_res, Err(pd_storage::StorageError::Cancelled))
                            {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            bulk_res?;
                        }

                        if opp_entries.is_empty() {
                            return Ok(bp);
                        }
                        // Sort by (hand_local_idx, player_id, seat_idx) so each hand's events are decoded ONCE!
                        opp_entries.sort_unstable();
                        opp_entries.dedup_by_key(|x| (x.0, x.1));
                        let last_b_idx = opp_entries
                            .last()
                            .map(|x| seg.event_block_for_hand_idx(x.0))
                            .unwrap_or(0);
                        let mut ev_cursor = EventSuperchunkCursor::new(seg);

                        let mut i = 0usize;
                        let mut grp_i = 0usize;
                        while i < opp_entries.len() {
                            if (grp_i & 0xFF) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            grp_i += 1;
                            let h_idx = opp_entries[i].0;
                            let start = i;
                            i += 1;
                            while i < opp_entries.len() && opp_entries[i].0 == h_idx {
                                i += 1;
                            }
                            let hand = &hands[h_idx as usize];
                            let remaining_after = opp_entries.len().saturating_sub(i);
                            let ev_slice = ev_cursor.read_for_hand(
                                hand,
                                h_idx,
                                remaining_after,
                                last_b_idx,
                                is_cancelled,
                            )?;
                            let (_, seat_post_aggr, seat_post_decs) =
                                count_postflop_events(ev_slice);
                            for &(_, opp, seat_idx) in &opp_entries[start..i] {
                                let s = seat_idx as usize;
                                if s < 16 && seat_post_decs[s] > 0 {
                                    let entry = bp.entry(opp).or_default();
                                    entry.post_aggr += seat_post_aggr[s];
                                    entry.post_decs += seat_post_decs[s];
                                }
                            }
                        }
                        Ok(bp)
                    })
                    .collect::<Result<Vec<_>>>()
            })?;
            for part_bp in opp_parts {
                for (pid, src) in part_bp {
                    let dst = base_post.entry(pid).or_default();
                    dst.post_aggr += src.post_aggr;
                    dst.post_decs += src.post_decs;
                }
            }
        }
    }

    let mut pairs_evaluated = 0usize;
    let mut chipdump_candidates = Vec::new();
    let mut softplay_candidates = Vec::new();
    let mut z_vals = Vec::new();
    let mut ratio_vals = Vec::new();

    for ((pa, pb), mut acc) in pair_acc {
        if acc.shared_hands < cfg.min_shared_hands {
            continue;
        }
        pairs_evaluated += 1;

        // Chipdump check
        if acc.h2h_pots >= cfg.min_h2h_pots {
            let summary = HonestSummary::from_slice(&acc.transfers_bb);
            let n_f = summary.n as f64;
            let mean = summary.mean.unwrap_or(0.0);
            let sigma = summary.std_dev.unwrap_or(0.0);
            let z_opt = if sigma > 1e-9 && n_f > 1.0 {
                Some(mean / (sigma / n_f.sqrt()))
            } else if mean.abs() > 1e-9 && n_f >= cfg.min_h2h_pots as f64 {
                // Zero variance with consistent one-way transfer!
                Some(mean.signum() * 10.0)
            } else {
                None
            };
            if let Some(z) = z_opt {
                if z.abs() >= cfg.min_chipdump_z {
                    z_vals.push(z.abs());
                    let (donor, receiver, signed_net, signed_ev, recv_sd_wins) = if summary.sum >= 0.0
                    {
                        (
                            pa,
                            pb,
                            summary.sum,
                            acc.ev_transfer_bb_sum,
                            acc.h2h_showdowns.saturating_sub(acc.a_sd_wins),
                        )
                    } else {
                        (
                            pb,
                            pa,
                            -summary.sum,
                            -acc.ev_transfer_bb_sum,
                            acc.a_sd_wins,
                        )
                    };
                    acc.swing_hands
                        .sort_by(|x, y| y.0.total_cmp(&x.0).then_with(|| x.1.cmp(&y.1)));
                    let ev_uids: Vec<u64> = acc
                        .swing_hands
                        .iter()
                        .take(cfg.max_evidence_hands)
                        .map(|(_, uid)| *uid)
                        .collect();

                    chipdump_candidates.push(ChipdumpCandidate {
                        donor_player_id: donor,
                        donor_player_name: resolve_name(db, donor),
                        receiver_player_id: receiver,
                        receiver_player_name: resolve_name(db, receiver),
                        shared_hands: acc.shared_hands,
                        h2h_pots: acc.h2h_pots,
                        net_transfer_bb: signed_net,
                        ev_transfer_bb: signed_ev,
                        transfer_bb_per_100: Some((signed_net / n_f) * 100.0),
                        transfer_std_dev_bb: summary.std_dev,
                        z_score: Some(z.abs()),
                        p_value_two_sided: Some(normal_p_two_sided(z)),
                        h2h_showdowns: acc.h2h_showdowns,
                        receiver_sd_wins: recv_sd_wins,
                        evidence_hand_uids: ev_uids,
                    });
                }
            }
        }

        // Softplay check
        if acc.h2h_pots >= cfg.min_h2h_pots && acc.h2h_post_decs >= 4 {
            let h2h_aggr = 100.0 * (acc.h2h_post_aggr as f64) / (acc.h2h_post_decs as f64);
            let ba = base_post.get(&pa);
            let bb_stat = base_post.get(&pb);
            let base_aggr_cnt = ba.map_or(0, |x| x.post_aggr) + bb_stat.map_or(0, |x| x.post_aggr);
            let base_dec_cnt = ba.map_or(0, |x| x.post_decs) + bb_stat.map_or(0, |x| x.post_decs);
            // Subtract pair's own H2H decisions so baseline measures play vs REST of field
            let rest_aggr = base_aggr_cnt.saturating_sub(acc.h2h_post_aggr);
            let rest_decs = base_dec_cnt.saturating_sub(acc.h2h_post_decs);
            let base_aggr_pct = if rest_decs >= 4 {
                Some(100.0 * (rest_aggr as f64) / (rest_decs as f64))
            } else if base_dec_cnt >= 4 {
                Some(100.0 * (base_aggr_cnt as f64) / (base_dec_cnt as f64))
            } else {
                None
            };
            let aggr_ratio = base_aggr_pct
                .filter(|&b| b > 1e-6)
                .map(|b| h2h_aggr / b);
            let checkdown_pct = if acc.h2h_saw_flop > 0 {
                Some(100.0 * (acc.h2h_checkdowns as f64) / (acc.h2h_saw_flop as f64))
            } else {
                None
            };
            let saw_flop_pct = Some(100.0 * (acc.h2h_saw_flop as f64) / (acc.h2h_pots as f64));

            if aggr_ratio.is_some_and(|r| r <= cfg.max_softplay_aggr_ratio) {
                if let Some(r) = aggr_ratio {
                    ratio_vals.push(r);
                }
                softplay_candidates.push(SoftplayCandidate {
                    player_a_id: pa,
                    player_a_name: resolve_name(db, pa),
                    player_b_id: pb,
                    player_b_name: resolve_name(db, pb),
                    shared_hands: acc.shared_hands,
                    h2h_pots: acc.h2h_pots,
                    h2h_aggr_pct: Some(h2h_aggr),
                    baseline_aggr_pct: base_aggr_pct,
                    aggr_ratio,
                    checkdown_pct,
                    h2h_saw_flop_pct: saw_flop_pct,
                    evidence_hand_uids: acc.soft_hands,
                });
            }
        }
    }

    chipdump_candidates.sort_by(|a, b| {
        b.z_score
            .unwrap_or(0.0)
            .total_cmp(&a.z_score.unwrap_or(0.0))
            .then_with(|| b.net_transfer_bb.total_cmp(&a.net_transfer_bb))
            .then_with(|| {
                (a.donor_player_id, a.receiver_player_id)
                    .cmp(&(b.donor_player_id, b.receiver_player_id))
            })
    });
    softplay_candidates.sort_by(|a, b| {
        a.aggr_ratio
            .unwrap_or(1.0)
            .total_cmp(&b.aggr_ratio.unwrap_or(1.0))
            .then_with(|| b.h2h_pots.cmp(&a.h2h_pots))
            .then_with(|| (a.player_a_id, a.player_b_id).cmp(&(b.player_a_id, b.player_b_id)))
    });

    Ok(ChipdumpSoftplayReport {
        hands_scanned,
        pairs_evaluated,
        chipdump_candidates,
        softplay_candidates,
        chipdump_z_summary: HonestSummary::from_slice(&z_vals),
        softplay_ratio_summary: HonestSummary::from_slice(&ratio_vals),
    })
}

#[cfg(test)]
mod ws4_parity_tests {
    use super::*;
    use pd_model::{
        canonicalize_and_verify, BoardSet, Card, Currency, GameFormat, GameType, HoleCards,
        RawEvent, RawParsedHand, RawSeat, UNIT_SCALE,
    };

    fn mk_3max_hand(
        hid: &str,
        ts: i64,
        p1: &str,
        p2: &str,
        p3: &str,
        p1_wins_flop: bool,
        softplay_checkdown: bool,
    ) -> pd_model::CanonicalHand {
        let bb = 100 * UNIT_SCALE;
        let seats = vec![
            RawSeat {
                seat_no: 1,
                player_name: p1.to_string(),
                starting_stack: 100 * bb,
                bounty: 0,
                is_hero: true,
                is_sitting_out: false,
                hole_cards: HoleCards::parse_tokens("As Ks"),
                showed_hand: true,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: p2.to_string(),
                starting_stack: 100 * bb,
                bounty: 0,
                is_hero: false,
                is_sitting_out: false,
                hole_cards: HoleCards::parse_tokens("Qd Jd"),
                showed_hand: true,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 3,
                player_name: p3.to_string(),
                starting_stack: 100 * bb,
                bounty: 0,
                is_hero: false,
                is_sitting_out: false,
                hole_cards: HoleCards::EMPTY,
                showed_hand: false,
                mucked_hand: false,
            },
        ];
        let mut events = vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: 3 * bb,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, 3 * bb - bb / 2),
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
        ];
        if softplay_checkdown {
            events.push(RawEvent::simple(2, Street::Flop, ActionKind::Check, 0));
            events.push(RawEvent::simple(1, Street::Flop, ActionKind::Check, 0));
            events.push(RawEvent::simple(2, Street::Turn, ActionKind::Check, 0));
            events.push(RawEvent::simple(1, Street::Turn, ActionKind::Check, 0));
            events.push(RawEvent::simple(2, Street::River, ActionKind::Check, 0));
            events.push(RawEvent::simple(1, Street::River, ActionKind::Check, 0));
            let winner = if p1_wins_flop { 1 } else { 2 };
            events.push(RawEvent::simple(winner, Street::Showdown, ActionKind::Collect, 7 * bb));
        } else {
            events.push(RawEvent::simple(2, Street::Flop, ActionKind::Check, 0));
            events.push(RawEvent::simple(1, Street::Flop, ActionKind::Bet, 4 * bb));
            events.push(RawEvent::simple(2, Street::Flop, ActionKind::Call, 4 * bb));
            events.push(RawEvent::simple(2, Street::Turn, ActionKind::Check, 0));
            events.push(RawEvent::simple(1, Street::Turn, ActionKind::Check, 0));
            events.push(RawEvent::simple(2, Street::River, ActionKind::Check, 0));
            events.push(RawEvent::simple(1, Street::River, ActionKind::Check, 0));
            let winner = if p1_wins_flop { 1 } else { 2 };
            events.push(RawEvent::simple(winner, Street::Showdown, ActionKind::Collect, 15 * bb));
        }
        let mut bs = BoardSet::EMPTY;
        for (i, tok) in ["Ah", "7c", "2d", "9s", "3h"].iter().enumerate() {
            bs.boards[0][i] = Card::parse(tok).unwrap();
        }
        bs.lens[0] = 5;
        bs.num_boards = 1;
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: hid.to_string(),
            tournament_id: None,
            table_name: "T1".to_string(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: ts,
            sb_units: bb / 2,
            bb_units: bb,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats,
            events,
            boards: bs,
            raw_text: format!("Hand #{hid}"),
        };
        canonicalize_and_verify(raw, 1, 1).unwrap()
    }

    #[test]
    fn ws4_coseat_chipdump_and_sample_batch_exact_parity() {
        let dir = std::env::temp_dir().join(format!(
            "pd_af_ws4_behav_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        // Segment 1: 24 hands (exercises bitset bulk path `> 2` AND multiway `> 16` bulk path!)
        let mut seg1 = Vec::new();
        for i in 0..24 {
            let third = if i % 2 == 0 { "RegC" } else { "RegD" };
            seg1.push(mk_3max_hand(
                &format!("s1_{i}"),
                1_750_000_000 + i * 60,
                "HeroA",
                "PartnerB",
                third,
                false, // PartnerB consistently wins from HeroA
                i % 3 == 0,
            ));
        }
        // Background hands so random seating expectation < observed
        for i in 0..40 {
            let p1 = format!("Pool{}", i % 10);
            let p2 = format!("Pool{}", (i + 3) % 10);
            let p3 = format!("Pool{}", (i + 7) % 10);
            seg1.push(mk_3max_hand(
                &format!("s1_bg_{i}"),
                1_750_005_000 + i * 60,
                &p1,
                &p2,
                &p3,
                i % 2 == 0,
                false,
            ));
        }
        db.ingest_hands("seg1.txt", seg1, vec![]).unwrap();

        // Segment 2: 2 hands of HeroA (exercises sparse `<= 2` path too!) + background hands
        let mut seg2 = Vec::new();
        for i in 0..2 {
            seg2.push(mk_3max_hand(
                &format!("s2_{i}"),
                1_750_020_000 + i * 60,
                "HeroA",
                "PartnerB",
                "RegC",
                false,
                true,
            ));
        }
        for i in 0..20 {
            seg2.push(mk_3max_hand(
                &format!("s2_bg_{i}"),
                1_750_025_000 + i * 60,
                "PartnerB",
                "RegD",
                "Pool0",
                true,
                false,
            ));
        }
        db.ingest_hands("seg2.txt", seg2, vec![]).unwrap();

        let id_a = db.resolve_player_id(Room::PokerStars, "HeroA").unwrap().unwrap();
        let id_b = db.resolve_player_id(Room::PokerStars, "PartnerB").unwrap().unwrap();
        let id_c = db.resolve_player_id(Room::PokerStars, "RegC").unwrap().unwrap();
        let id_d = db.resolve_player_id(Room::PokerStars, "RegD").unwrap().unwrap();

        // 1. Coseat exact parity: full DB vs target_player_id vs focus_player_ids
        let full_cs = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 5,
                min_ratio: 1.0,
                max_evidence_hands: 10,
                ..Default::default()
            },
        )
        .unwrap();
        let target_cs = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 5,
                min_ratio: 1.0,
                max_evidence_hands: 10,
                target_player_id: Some(id_a),
                ..Default::default()
            },
        )
        .unwrap();
        let full_a_edges: Vec<&CoseatEdge> = full_cs
            .edges
            .iter()
            .filter(|e| e.player_a_id == id_a || e.player_b_id == id_a)
            .collect();
        assert_eq!(target_cs.total_hands_scanned, full_cs.total_hands_scanned);
        assert_eq!(target_cs.edges.len(), full_a_edges.len());
        assert!(!target_cs.edges.is_empty());
        for (got, exp) in target_cs.edges.iter().zip(full_a_edges.iter()) {
            assert_eq!(got.player_a_id, exp.player_a_id);
            assert_eq!(got.player_b_id, exp.player_b_id);
            assert_eq!(got.shared_hands, exp.shared_hands);
            assert_eq!(got.hands_a, exp.hands_a);
            assert_eq!(got.hands_b, exp.hands_b);
            assert!((got.expected_hands - exp.expected_hands).abs() < 1e-12);
            assert_eq!(got.evidence_hand_uids, exp.evidence_hand_uids);
        }

        let focus_ids = vec![id_a, id_b, id_c, id_d];
        let focus_set: HashSet<u64> = focus_ids.iter().copied().collect();
        let focus_cs = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 5,
                min_ratio: 1.0,
                max_evidence_hands: 10,
                focus_player_ids: Some(focus_ids.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let full_f_edges: Vec<&CoseatEdge> = full_cs
            .edges
            .iter()
            .filter(|e| focus_set.contains(&e.player_a_id) && focus_set.contains(&e.player_b_id))
            .collect();
        assert_eq!(focus_cs.total_hands_scanned, full_cs.total_hands_scanned);
        assert_eq!(focus_cs.edges.len(), full_f_edges.len());
        for (got, exp) in focus_cs.edges.iter().zip(full_f_edges.iter()) {
            assert_eq!(got.player_a_id, exp.player_a_id);
            assert_eq!(got.player_b_id, exp.player_b_id);
            assert_eq!(got.shared_hands, exp.shared_hands);
            assert!((got.expected_hands - exp.expected_hands).abs() < 1e-12);
            assert_eq!(got.evidence_hand_uids, exp.evidence_hand_uids);
        }

        // 2. Chipdump/Softplay exact parity: full DB vs target_player_id vs focus_player_ids
        let full_cd = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 5,
                min_h2h_pots: 5,
                min_chipdump_z: 1.5,
                max_softplay_aggr_ratio: 1.5,
                max_evidence_hands: 10,
                ..Default::default()
            },
        )
        .unwrap();
        let target_cd = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 5,
                min_h2h_pots: 5,
                min_chipdump_z: 1.5,
                max_softplay_aggr_ratio: 1.5,
                max_evidence_hands: 10,
                target_player_id: Some(id_a),
                ..Default::default()
            },
        )
        .unwrap();
        let focus_cd = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 5,
                min_h2h_pots: 5,
                min_chipdump_z: 1.5,
                max_softplay_aggr_ratio: 1.5,
                max_evidence_hands: 10,
                focus_player_ids: Some(focus_ids.clone()),
                ..Default::default()
            },
        )
        .unwrap();

        let full_ab_cd = full_cd
            .chipdump_candidates
            .iter()
            .find(|c| {
                (c.donor_player_id == id_a && c.receiver_player_id == id_b)
                    || (c.donor_player_id == id_b && c.receiver_player_id == id_a)
            })
            .expect("full DB must detect HeroA->PartnerB chipdump");
        let target_ab_cd = target_cd
            .chipdump_candidates
            .iter()
            .find(|c| c.donor_player_id == id_a && c.receiver_player_id == id_b)
            .expect("target mode must detect HeroA->PartnerB chipdump");
        let focus_ab_cd = focus_cd
            .chipdump_candidates
            .iter()
            .find(|c| c.donor_player_id == id_a && c.receiver_player_id == id_b)
            .expect("focus mode must detect HeroA->PartnerB chipdump");

        assert_eq!(target_ab_cd, full_ab_cd);
        assert_eq!(focus_ab_cd, full_ab_cd);

        // 3. Batched sample UIDs exact parity vs single-player collector
        let batched =
            collect_player_sample_uids_batch_ephemeral(&db, &focus_ids, 7, &|| false).unwrap();
        for &pid in &focus_ids {
            let single = collect_player_sample_uids_ephemeral(&db, pid, 7);
            assert_eq!(batched.get(&pid).cloned().unwrap_or_default(), single);
        }

        // 4. With WS1 `hand_seats_hot` built + a segment containing 0 focus players,
        //    verify `detect_coseat` (target + focus) stays 100% identical AND cancels cleanly.
        let unrelated: Vec<_> = (0..10)
            .map(|i| {
                mk_3max_hand(
                    &format!("unrel_{i}"),
                    1_750_090_000 + i * 60,
                    "OtherX",
                    "OtherY",
                    "OtherZ",
                    true,
                    false,
                )
            })
            .collect();
        db.ingest_hands("seg_unrelated.txt", unrelated, vec![]).unwrap();
        db.ensure_fast_indexes().unwrap();

        let full_cs_hot = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 5,
                min_ratio: 1.0,
                max_evidence_hands: 10,
                ..Default::default()
            },
        )
        .unwrap();
        let target_cs_hot = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 5,
                min_ratio: 1.0,
                max_evidence_hands: 10,
                target_player_id: Some(id_a),
                ..Default::default()
            },
        )
        .unwrap();
        let focus_cs_hot = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 5,
                min_ratio: 1.0,
                max_evidence_hands: 10,
                focus_player_ids: Some(focus_ids.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let full_a_hot: Vec<&CoseatEdge> = full_cs_hot
            .edges
            .iter()
            .filter(|e| e.player_a_id == id_a || e.player_b_id == id_a)
            .collect();
        assert_eq!(target_cs_hot.edges.len(), full_a_hot.len());
        for (got, exp) in target_cs_hot.edges.iter().zip(full_a_hot.iter()) {
            assert_eq!(got.shared_hands, exp.shared_hands);
            assert_eq!(got.hands_a, exp.hands_a);
            assert_eq!(got.hands_b, exp.hands_b);
            assert!((got.expected_hands - exp.expected_hands).abs() < 1e-12);
            assert_eq!(got.evidence_hand_uids, exp.evidence_hand_uids);
        }
        let full_f_hot: Vec<&CoseatEdge> = full_cs_hot
            .edges
            .iter()
            .filter(|e| focus_set.contains(&e.player_a_id) && focus_set.contains(&e.player_b_id))
            .collect();
        assert_eq!(focus_cs_hot.edges.len(), full_f_hot.len());
        for (got, exp) in focus_cs_hot.edges.iter().zip(full_f_hot.iter()) {
            assert_eq!(got.shared_hands, exp.shared_hands);
            assert!((got.expected_hands - exp.expected_hands).abs() < 1e-12);
            assert_eq!(got.evidence_hand_uids, exp.evidence_hand_uids);
        }

        // 5. Verify mid-segment cancellation helper returns StatsError::Cancelled cleanly.
        let cancelled_res = detect_coseat_cancellable(
            &db,
            &CoseatConfig {
                focus_player_ids: Some(focus_ids.clone()),
                ..Default::default()
            },
            &|| true,
        );
        assert!(matches!(
            cancelled_res,
            Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled))
        ));
        let seg0 = &db.segments()[0];
        let mems: Vec<(u64, Option<i64>, Option<i64>)> =
            focus_ids.iter().map(|&pid| (pid, None, None)).collect();
        let polled_cancel =
            read_multi_player_hands_polled(seg0, &mems, 0, &|| true, |_, _, _| true);
        assert!(matches!(
            polled_cancel,
            Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled))
        ));

        // 6. Roll back one upload (`seg2`) and verify chipdump focus/target/full stay 100% identical
        //    under tombstoned records (both `> 16` bulk multiway path and `<= 16` fallback).
        let seg2_uid = db.segments()[1].header().upload_id;
        assert!(seg2_uid > 0);
        db.rollback_upload(seg2_uid).unwrap();
        let cd_full_tb = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 5,
                min_h2h_pots: 5,
                min_chipdump_z: 1.5,
                max_softplay_aggr_ratio: 1.5,
                max_evidence_hands: 10,
                ..Default::default()
            },
        )
        .unwrap();
        let cd_focus_tb = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 5,
                min_h2h_pots: 5,
                min_chipdump_z: 1.5,
                max_softplay_aggr_ratio: 1.5,
                max_evidence_hands: 10,
                focus_player_ids: Some(vec![id_a, id_b]),
                ..Default::default()
            },
        )
        .unwrap();
        let cd_target_tb = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 5,
                min_h2h_pots: 5,
                min_chipdump_z: 1.5,
                max_softplay_aggr_ratio: 1.5,
                max_evidence_hands: 10,
                target_player_id: Some(id_a),
                ..Default::default()
            },
        )
        .unwrap();
        let exp_tb = cd_full_tb
            .chipdump_candidates
            .iter()
            .find(|c| c.donor_player_id == id_a && c.receiver_player_id == id_b)
            .expect("full DB must keep live HeroA->PartnerB chipdump after rollback");
        assert_eq!(cd_focus_tb.chipdump_candidates.first(), Some(exp_tb));
        assert_eq!(
            cd_target_tb
                .chipdump_candidates
                .iter()
                .find(|c| c.donor_player_id == id_a && c.receiver_player_id == id_b),
            Some(exp_tb)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws4_w25_coseat_non_hero_strata_and_deferred_evidence_parity() {
        let dir = std::env::temp_dir().join(format!(
            "pd_af_w25_coseat_strata_ev_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut db = Database::open_or_create(&dir).unwrap();

        let mk_stratum_hand = |id: &str, ts: i64, bb: i64, p1: &str, p2: &str| {
            let mut bs = BoardSet::EMPTY;
            bs.boards[0][0] = Card::parse("As").unwrap();
            bs.boards[0][1] = Card::parse("Kd").unwrap();
            bs.boards[0][2] = Card::parse("2c").unwrap();
            bs.lens[0] = 3;
            bs.num_boards = 1;
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: id.into(),
                tournament_id: None,
                table_name: "T_Strata".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 2,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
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
                total_pot_reported: Some(bb * 2),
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
                        starting_stack: bb * 100,
                        bounty: 0,
                        hole_cards: HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: p2.into(),
                        starting_stack: bb * 100,
                        bounty: 0,
                        hole_cards: HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::PostSb,
                        amount: bb / 2,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 2,
                        street: Street::Preflop,
                        action: ActionKind::PostBb,
                        amount: bb,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::Call,
                        amount: bb / 2,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 2,
                        street: Street::Preflop,
                        action: ActionKind::Check,
                        amount: 0,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 2,
                        street: Street::Flop,
                        action: ActionKind::Check,
                        amount: 0,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Flop,
                        action: ActionKind::Bet,
                        amount: bb,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 2,
                        street: Street::Flop,
                        action: ActionKind::Fold,
                        amount: 0,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Flop,
                        action: ActionKind::UncalledReturn,
                        amount: bb,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Showdown,
                        action: ActionKind::Collect,
                        amount: bb * 2,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                ],
                boards: bs,
                raw_text: format!("Hand #{id}"),
            };
            canonicalize_and_verify(raw, 1, 1).unwrap()
        };

        // Two segments: HeroT ONLY plays in bb=10_000 (stratum 1).
        // OppX plays 10 hands with HeroT in bb=10_000 AND 15 hands in bb=20_000 (non-hero stratum 2!).
        // Background players inflate stratum 1 so HeroT-OppX ratio >= 1.0.
        for seg_i in 0..2i64 {
            let mut batch = Vec::new();
            for j in 0..5i64 {
                let ts = 1_755_000_000 + seg_i * 100_000 + j * 100;
                batch.push(mk_stratum_hand(
                    &format!("s{seg_i}_hx_{j}"),
                    ts,
                    10_000,
                    "HeroT",
                    "OppX",
                ));
                batch.push(mk_stratum_hand(
                    &format!("s{seg_i}_hy_{j}"),
                    ts + 10,
                    10_000,
                    "HeroT",
                    "OppY",
                ));
            }
            for j in 0..10i64 {
                let ts = 1_755_000_000 + seg_i * 100_000 + 2_000 + j * 100;
                batch.push(mk_stratum_hand(
                    &format!("s{seg_i}_bg_{j}"),
                    ts,
                    10_000,
                    &format!("BgA_{}", j % 4),
                    &format!("BgB_{}", j % 4),
                ));
            }
            // Non-hero stratum (bb=20_000): OppX plays 8 hands in seg0, 7 hands in seg1 (total 15)
            let extra = if seg_i == 0 { 8 } else { 7 };
            for j in 0..extra {
                let ts = 1_755_000_000 + seg_i * 100_000 + 5_000 + j * 100;
                batch.push(mk_stratum_hand(
                    &format!("s{seg_i}_nonhero_{j}"),
                    ts,
                    20_000,
                    "OppX",
                    "HighReg",
                ));
            }
            db.ingest_hands(&format!("strata_{seg_i}.txt"), batch, vec![])
                .unwrap();
        }

        let id_hero = db
            .resolve_player_id(Room::PokerStars, "HeroT")
            .unwrap()
            .unwrap();
        let id_oppx = db
            .resolve_player_id(Room::PokerStars, "OppX")
            .unwrap()
            .unwrap();

        let check_parity = |db: &Database, label: &str| {
            let full = detect_coseat(
                db,
                &CoseatConfig {
                    min_shared_hands: 5,
                    min_ratio: 1.0,
                    max_evidence_hands: 7, // spans seg0 (5) + first 2 of seg1!
                    ..Default::default()
                },
            )
            .unwrap();
            let target = detect_coseat(
                db,
                &CoseatConfig {
                    min_shared_hands: 5,
                    min_ratio: 1.0,
                    max_evidence_hands: 7,
                    target_player_id: Some(id_hero),
                    ..Default::default()
                },
            )
            .unwrap();

            let full_hero: Vec<&CoseatEdge> = full
                .edges
                .iter()
                .filter(|e| e.player_a_id == id_hero || e.player_b_id == id_hero)
                .collect();
            assert_eq!(target.edges.len(), full_hero.len(), "{label}: edge count");
            assert_eq!(
                target.total_hands_scanned, full.total_hands_scanned,
                "{label}: total_hands_scanned"
            );

            let mut saw_oppx = false;
            for (got, exp) in target.edges.iter().zip(full_hero.iter()) {
                assert_eq!(got.player_a_id, exp.player_a_id, "{label}: player_a_id");
                assert_eq!(got.player_b_id, exp.player_b_id, "{label}: player_b_id");
                assert_eq!(got.shared_hands, exp.shared_hands, "{label}: shared_hands");
                assert_eq!(got.hands_a, exp.hands_a, "{label}: hands_a");
                assert_eq!(got.hands_b, exp.hands_b, "{label}: hands_b");
                assert!(
                    (got.expected_hands - exp.expected_hands).abs() < 1e-12,
                    "{label}: expected_hands got={} exp={}",
                    got.expected_hands,
                    exp.expected_hands
                );
                assert_eq!(
                    got.evidence_hand_uids, exp.evidence_hand_uids,
                    "{label}: deferred evidence UIDs/order must match full-DB bit-for-bit"
                );
                if got.player_a_id == id_oppx || got.player_b_id == id_oppx {
                    saw_oppx = true;
                    let oppx_hands = if got.player_a_id == id_oppx {
                        got.hands_a
                    } else {
                        got.hands_b
                    };
                    // 10 shared hands in bb=10_000 + 15 hands in non-hero bb=20_000 = 25!
                    assert_eq!(
                        oppx_hands, 25,
                        "{label}: OppX hands_b must include non-hero strata hands"
                    );
                    assert_eq!(got.evidence_hand_uids.len(), 7);
                }
            }
            assert!(saw_oppx, "{label}: OppX edge must be present");
        };

        // Cold path (no hand_seats_hot sidecars)
        check_parity(&db, "cold");
        // Hot path (with hand_seats_hot + decisions_hot sidecars -> exercises single-pass fused coseat + zero-Zstd chipdump!)
        db.ensure_fast_indexes().unwrap();
        check_parity(&db, "hot_fused");

        let cd_cold_target = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 1,
                min_h2h_pots: 1,
                min_chipdump_z: 0.0,
                max_softplay_aggr_ratio: 10.0,
                max_evidence_hands: 7,
                target_player_id: Some(id_hero),
                ..Default::default()
            },
        )
        .unwrap();
        let cd_cold_focus = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 1,
                min_h2h_pots: 1,
                min_chipdump_z: 0.0,
                max_softplay_aggr_ratio: 10.0,
                max_evidence_hands: 7,
                focus_player_ids: Some(vec![id_hero, id_oppx]),
                ..Default::default()
            },
        )
        .unwrap();

        pd_stats::ensure_decisions_sidecars(&db).unwrap();
        let cd_lean_target = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 1,
                min_h2h_pots: 1,
                min_chipdump_z: 0.0,
                max_softplay_aggr_ratio: 10.0,
                max_evidence_hands: 7,
                target_player_id: Some(id_hero),
                ..Default::default()
            },
        )
        .unwrap();
        let cd_lean_focus = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 1,
                min_h2h_pots: 1,
                min_chipdump_z: 0.0,
                max_softplay_aggr_ratio: 10.0,
                max_evidence_hands: 7,
                focus_player_ids: Some(vec![id_hero, id_oppx]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cd_lean_target, cd_cold_target);
        assert_eq!(cd_lean_focus, cd_cold_focus);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
