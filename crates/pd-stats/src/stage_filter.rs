//! Shared lazy tournament-stage (`× Start`) and Mystery Bounty phase (`pre_bounty` / `active`)
//! filters with snapshot-bound `Database` caches.
//!
//! Speed invariant:
//! - When `min_stage_x` and `max_stage_x` are both `None`, `resolve_stage_base_stacks` returns
//!   `Ok(None)` immediately (zero allocations, zero segment reads).
//! - When `mystery_bounty_phase` is `None`, `resolve_mystery_bounty_starts` returns `Ok(None)`
//!   immediately.

use crate::error::{Result, StatsError};
use crate::query::{CompiledFilter, Subject, ALL_TOURNEY_FORMAT_MASK};
use crate::vm::stats_pool;
use pd_model::{
    hand_flags, pf_flags, EventV2Rec, GameFormat, HandRec, MysteryBountyPhase, PlayerHandRec,
    Units,
};
use pd_storage::{Database, SegmentReader};
use rayon::prelude::*;
use std::collections::{hash_map::DefaultHasher, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const SMALL_EXPLICIT_S0_THRESHOLD: usize = 64;

pub(crate) enum StageBaseStacks {
    ByPlayerTourney(Arc<HashMap<(u64, u8, u64), Units>>),
    ByTourney(Arc<HashMap<(u8, u64), Units>>),
}

impl StageBaseStacks {
    #[inline]
    pub(crate) fn get(&self, player_id: u64, room_id: u8, tournament_hash: u64) -> Option<Units> {
        if tournament_hash == 0 {
            return None;
        }
        match self {
            Self::ByPlayerTourney(m) => m.get(&(player_id, room_id, tournament_hash)).copied(),
            Self::ByTourney(m) => m.get(&(room_id, tournament_hash)).copied(),
        }
    }
}

pub(crate) type MysteryBountyStarts = Arc<HashMap<(u8, u64), (i64, u64)>>;

#[inline]
pub(crate) fn merge_stage_x_bounds(
    a_lo: Option<f64>,
    a_hi: Option<f64>,
    b_lo: Option<f64>,
    b_hi: Option<f64>,
) -> (Option<f64>, Option<f64>) {
    let lo = match (a_lo, b_lo) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, y) => x.or(y),
    };
    let hi = match (a_hi, b_hi) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    };
    (lo, hi)
}

#[inline]
fn poll_cancel(flag: &AtomicBool, cancel: Option<&(dyn Fn() -> bool + Sync)>) -> bool {
    if flag.load(Ordering::Relaxed) {
        return true;
    }
    if let Some(cb) = cancel {
        if cb() {
            flag.store(true, Ordering::Relaxed);
            return true;
        }
    }
    false
}

/// Computes the average starting stack across all seats visible in a hand (matching `pot_report.rs`).
#[inline]
pub(crate) fn compute_avg_table_stack_units(
    player: &PlayerHandRec,
    events: &[EventV2Rec],
) -> f64 {
    let hero_seat = player.seat_idx;
    let mut seen_stack_mask: u16 = 0;
    let mut table_stack_sum: i128 = 0;
    let mut table_stack_cnt: u8 = 0;

    for ev in events {
        let seat = ev.actor_seat;
        if seat < 16 {
            let bit = 1u16 << seat;
            if (seen_stack_mask & bit) == 0 {
                let init = ev.own_stack_before.saturating_add(ev.actor_invested_before);
                if init > 0 {
                    seen_stack_mask |= bit;
                    table_stack_sum += init as i128;
                    table_stack_cnt += 1;
                }
            }
        }
    }
    if hero_seat < 16 && player.starting_stack > 0 && (seen_stack_mask & (1u16 << hero_seat)) == 0 {
        table_stack_sum += player.starting_stack as i128;
        table_stack_cnt += 1;
    }
    if table_stack_cnt > 0 {
        table_stack_sum as f64 / table_stack_cnt as f64
    } else {
        player.starting_stack.max(0) as f64
    }
}

/// Faster per-hand version returning `avg_table_stack_units` across all seats present in `events`
/// (valid for MultiSeat reuse across all seats in the same hand when every seated player acts/posts).
#[inline]
pub(crate) fn compute_hand_table_stack_sum_mask(events: &[EventV2Rec]) -> (i128, u8, u16) {
    let mut seen_stack_mask: u16 = 0;
    let mut table_stack_sum: i128 = 0;
    let mut table_stack_cnt: u8 = 0;
    for ev in events {
        let seat = ev.actor_seat;
        if seat < 16 {
            let bit = 1u16 << seat;
            if (seen_stack_mask & bit) == 0 {
                let init = ev.own_stack_before.saturating_add(ev.actor_invested_before);
                if init > 0 {
                    seen_stack_mask |= bit;
                    table_stack_sum += init as i128;
                    table_stack_cnt += 1;
                }
            }
        }
    }
    (table_stack_sum, table_stack_cnt, seen_stack_mask)
}

#[inline]
pub(crate) fn finish_avg_table_stack_units(
    player: &PlayerHandRec,
    mut sum: i128,
    mut cnt: u8,
    seen_mask: u16,
) -> f64 {
    let hero_seat = player.seat_idx;
    if hero_seat < 16 && player.starting_stack > 0 && (seen_mask & (1u16 << hero_seat)) == 0 {
        sum += player.starting_stack as i128;
        cnt += 1;
    }
    if cnt > 0 {
        sum as f64 / cnt as f64
    } else {
        player.starting_stack.max(0) as f64
    }
}

#[inline]
pub(crate) fn passes_stage_x_bounds(
    stage_base: Option<&StageBaseStacks>,
    seg: &SegmentReader,
    hand: &HandRec,
    rec: &PlayerHandRec,
    avg_table_stack_units: f64,
    min_stage_x: Option<f64>,
    max_stage_x: Option<f64>,
) -> bool {
    let Some(base) = stage_base else {
        return true;
    };
    if !GameFormat::from_u8(hand.format).is_tournament() || !seg.has_tournament_hashes() {
        return false;
    }
    let th = seg.tournament_hash(rec.hand_local_idx);
    let Some(s0) = base.get(rec.player_id, hand.room_id, th) else {
        return false;
    };
    if s0 <= 0 {
        return false;
    }
    let stage_x = avg_table_stack_units / (s0 as f64);
    if let Some(lo) = min_stage_x {
        if stage_x < lo {
            return false;
        }
    }
    if let Some(hi) = max_stage_x {
        if stage_x > hi {
            return false;
        }
    }
    true
}

#[inline]
pub(crate) fn passes_stage_x_filter(
    stage_base: Option<&StageBaseStacks>,
    seg: &SegmentReader,
    hand: &HandRec,
    rec: &PlayerHandRec,
    avg_table_stack_units: f64,
    filter: &CompiledFilter,
) -> bool {
    passes_stage_x_bounds(
        stage_base,
        seg,
        hand,
        rec,
        avg_table_stack_units,
        filter.min_stage_x,
        filter.max_stage_x,
    )
}

#[inline]
pub(crate) fn passes_mystery_phase(
    starts: Option<&HashMap<(u8, u64), (i64, u64)>>,
    seg: &SegmentReader,
    hand: &HandRec,
    local_idx: u32,
    phase: Option<MysteryBountyPhase>,
) -> bool {
    let Some(want) = phase else {
        return true;
    };
    if hand.format != GameFormat::MysteryBounty as u8 {
        return false;
    }
    let is_active = (hand.flags & hand_flags::HAS_BOUNTY_ELIM) != 0
        || (seg.has_tournament_hashes() && {
            let th = seg.tournament_hash(local_idx);
            th != 0
                && starts
                    .and_then(|m| m.get(&(hand.room_id, th)))
                    .is_some_and(|&(s_ts, s_uid)| (hand.timestamp_utc, hand.hand_uid) >= (s_ts, s_uid))
        });
    match want {
        MysteryBountyPhase::Active => is_active,
        MysteryBountyPhase::PreBounty => !is_active,
    }
}

#[inline]
pub(crate) fn passes_mystery_phase_filter(
    starts: Option<&HashMap<(u8, u64), (i64, u64)>>,
    seg: &SegmentReader,
    hand: &HandRec,
    local_idx: u32,
    filter: &CompiledFilter,
) -> bool {
    passes_mystery_phase(starts, seg, hand, local_idx, filter.mystery_bounty_phase)
}

/// Lazily resolves initial tournament stacks `S0` (with snapshot-bound `Database` caching).
///
/// Returns `Ok(None)` immediately when both `min_stage_x` and `max_stage_x` are `None`.
pub(crate) fn resolve_stage_base_stacks(
    db: &Database,
    subject: &Subject,
    min_stage_x: Option<f64>,
    max_stage_x: Option<f64>,
    tombstoned: &HashSet<u32>,
    cancel: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<Option<StageBaseStacks>> {
    if min_stage_x.is_none() && max_stage_x.is_none() {
        return Ok(None);
    }
    if let Some(lo) = min_stage_x {
        if !lo.is_finite() || lo < 0.0 {
            return Ok(Some(StageBaseStacks::ByTourney(Arc::new(HashMap::new()))));
        }
    }
    if let Some(hi) = max_stage_x {
        if !hi.is_finite() || hi < 0.0 {
            return Ok(Some(StageBaseStacks::ByTourney(Arc::new(HashMap::new()))));
        }
    }
    if let (Some(lo), Some(hi)) = (min_stage_x, max_stage_x) {
        if lo > hi {
            return Ok(Some(StageBaseStacks::ByTourney(Arc::new(HashMap::new()))));
        }
    }

    let sig = db.db_snapshot_sig();
    let has_tombstones = !tombstoned.is_empty();
    let cancel_flag = AtomicBool::new(false);

    // Small explicit subjects (`<= 64` members) MUST always use personal `ByPlayerTourney` S0,
    // even if a previous Pool query already warmed `tourney_s0_cache`.
    let explicit_list = subject.explicit_members();
    if let Some(members) = explicit_list
        .as_ref()
        .filter(|ms| ms.len() <= SMALL_EXPLICIT_S0_THRESHOLD)
    {
        if members.is_empty() {
            return Ok(Some(StageBaseStacks::ByPlayerTourney(Arc::new(HashMap::new()))));
        }
        let mut pids: Vec<u64> = members.iter().map(|m| m.player_id).collect();
        pids.sort_unstable();
        pids.dedup();
        let mut hasher = DefaultHasher::new();
        pids.hash(&mut hasher);
        let subj_hash = hasher.finish();
        if let Some(cached) = db.cached_subject_s0(subj_hash) {
            return Ok(Some(StageBaseStacks::ByPlayerTourney(cached)));
        }

        let collect_members: Vec<(u64, Option<i64>, Option<i64>)> =
            pids.iter().map(|&pid| (pid, None, None)).collect();
        let mut seg_groups = Vec::new();
        for seg in db.segments() {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                continue;
            }
            if hdr.n_hands == 0 || !seg.has_tournament_hashes() {
                continue;
            }
            if hdr.format_mask != 0 && (hdr.format_mask & ALL_TOURNEY_FORMAT_MASK) == 0 {
                continue;
            }
            let mut seg_members = Vec::new();
            for &(pid, lo, hi) in &collect_members {
                if seg.checked_player_csr_entry_for_scan(pid)?.is_some() {
                    seg_members.push((pid, lo, hi));
                }
            }
            if !seg_members.is_empty() {
                seg_groups.push((seg, seg_members));
            }
        }
        if seg_groups.is_empty() {
            let empty = Arc::new(HashMap::new());
            db.store_subject_s0(sig, subj_hash, Arc::clone(&empty));
            return Ok(Some(StageBaseStacks::ByPlayerTourney(empty)));
        }

        let room_checker = crate::vm::MemberRoomChecker::from_members(db, members)?;
        type AccMap = HashMap<(u64, u8, u64), (i64, u64, Units)>;
        let scan_seg = |seg: &SegmentReader,
                        seg_members: &[(u64, Option<i64>, Option<i64>)],
                        parallel_blocks: bool,
                        acc: &mut AccMap|
         -> Result<()> {
            let hands = seg.hands();
            let corrupt_found = AtomicBool::new(false);
            let recs = db.read_multi_player_hands_checked(
                seg,
                seg_members,
                0,
                parallel_blocks,
                Some(&cancel_flag),
                |raw_rec, _, _| {
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        corrupt_found.store(true, Ordering::Relaxed);
                        return false;
                    };
                    if !crate::vm::vm_player_rec_valid(hand, raw_rec)
                        || !room_checker.matches(raw_rec.player_id, hand.room_id)
                    {
                        corrupt_found.store(true, Ordering::Relaxed);
                        return false;
                    }
                    if raw_rec.starting_stack <= 0 {
                        return false;
                    }
                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                        return false;
                    }
                    if has_tombstones && tombstoned.contains(&hand.upload_id) {
                        return false;
                    }
                    (ALL_TOURNEY_FORMAT_MASK & (1u32 << (hand.format & 31))) != 0
                },
            )?;
            if corrupt_found.load(Ordering::Relaxed) {
                return Err(crate::vm::vm_segment_corrupt_err(seg));
            }
            for rec in recs {
                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                    continue;
                };
                if hand.timestamp_utc <= 0 || hand.bb_units <= 0 {
                    continue;
                }
                let th = seg.tournament_hash(rec.hand_local_idx);
                if th == 0 {
                    continue;
                }
                let k = (rec.player_id, hand.room_id, th);
                let cand = (hand.timestamp_utc, hand.hand_uid, rec.starting_stack);
                acc.entry(k)
                    .and_modify(|cur| {
                        if (cand.0, cand.1) < (cur.0, cur.1) {
                            *cur = cand;
                        }
                    })
                    .or_insert(cand);
            }
            Ok(())
        };

        let merged: AccMap = if seg_groups.len() <= 8 {
            let mut acc = AccMap::new();
            for (seg, seg_members) in seg_groups {
                if poll_cancel(&cancel_flag, cancel) {
                    return Err(StatsError::Cancelled);
                }
                scan_seg(seg, &seg_members, true, &mut acc)?;
            }
            acc
        } else {
            stats_pool().install(|| {
                seg_groups
                    .into_par_iter()
                    .try_fold(AccMap::new, |mut acc, (seg, seg_members)| -> Result<AccMap> {
                        if poll_cancel(&cancel_flag, cancel) {
                            return Err(StatsError::Cancelled);
                        }
                        scan_seg(seg, &seg_members, false, &mut acc)?;
                        Ok(acc)
                    })
                    .try_reduce(AccMap::new, |mut a, b| {
                        for (k, cand) in b {
                            a.entry(k)
                                .and_modify(|cur| {
                                    if (cand.0, cand.1) < (cur.0, cur.1) {
                                        *cur = cand;
                                    }
                                })
                                .or_insert(cand);
                        }
                        Ok(a)
                    })
            })?
        };
        let mut out = HashMap::with_capacity(merged.len());
        for (k, (_, _, stack)) in merged {
            out.insert(k, stack);
        }
        let arc = Arc::new(out);
        db.store_subject_s0(sig, subj_hash, Arc::clone(&arc));
        return Ok(Some(StageBaseStacks::ByPlayerTourney(arc)));
    }

    // Pool / large cohort: reuse snapshot-bound tournament S0 cache if already warm.
    if let Some(cached) = db.cached_tourney_s0() {
        return Ok(Some(StageBaseStacks::ByTourney(cached)));
    }

    // Pool / large cohort: build universal `(room_id, tournament_hash) -> S0` across ALL live
    // tournament segments and cache it on `Database` bound to `db_snapshot_sig`.
    let segs: Vec<&SegmentReader> = db
        .segments()
        .iter()
        .filter(|seg| {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                return false;
            }
            if hdr.n_hands == 0 || !seg.has_tournament_hashes() {
                return false;
            }
            hdr.format_mask == 0 || (hdr.format_mask & ALL_TOURNEY_FORMAT_MASK) != 0
        })
        .collect();
    if segs.is_empty() {
        let empty = Arc::new(HashMap::new());
        db.store_tourney_s0(sig, Arc::clone(&empty));
        return Ok(Some(StageBaseStacks::ByTourney(empty)));
    }

    type TourneyMap = HashMap<(u8, u64), (bool, i64, u64, u8, Units)>;
    let merged: TourneyMap = stats_pool().install(|| {
        segs.into_par_iter()
            .try_fold(
                || {
                    (
                        TourneyMap::new(),
                        Vec::<PlayerHandRec>::with_capacity(4096),
                        Vec::<u8>::new(),
                    )
                },
                |(mut acc, mut blk_buf, mut raw_chunk), seg| -> Result<_> {
                    if poll_cancel(&cancel_flag, cancel) {
                        return Err(StatsError::Cancelled);
                    }
                    let hands = seg.hands();
                    let mut loop_err: Option<StatsError> = None;
                    seg.for_each_player_block_bulk_cancellable(
                        Some(&cancel_flag),
                        &mut blk_buf,
                        &mut raw_chunk,
                        |blk| {
                            if loop_err.is_some() {
                                return;
                            }
                            if poll_cancel(&cancel_flag, cancel) {
                                loop_err = Some(StatsError::Cancelled);
                                return;
                            }
                            for &raw_rec in blk {
                                let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                    loop_err = Some(crate::vm::vm_segment_corrupt_err(seg));
                                    return;
                                };
                                if !crate::vm::vm_player_rec_valid(hand, &raw_rec) {
                                    loop_err = Some(crate::vm::vm_segment_corrupt_err(seg));
                                    return;
                                }
                                if raw_rec.starting_stack <= 0 {
                                    continue;
                                }
                                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                    continue;
                                }
                                if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                    continue;
                                }
                                if hand.timestamp_utc <= 0 || hand.bb_units <= 0 {
                                    continue;
                                }
                                if (ALL_TOURNEY_FORMAT_MASK & (1u32 << (hand.format & 31))) == 0 {
                                    continue;
                                }
                                let th = seg.tournament_hash(raw_rec.hand_local_idx);
                                if th == 0 {
                                    continue;
                                }
                                let k = (hand.room_id, th);
                                let cand = (
                                    (raw_rec.preflop_flags & pf_flags::IS_HERO) == 0,
                                    hand.timestamp_utc,
                                    hand.hand_uid,
                                    raw_rec.seat_idx,
                                    raw_rec.starting_stack,
                                );
                                acc.entry(k)
                                    .and_modify(|cur| {
                                        if (cand.0, cand.1, cand.2, cand.3)
                                            < (cur.0, cur.1, cur.2, cur.3)
                                        {
                                            *cur = cand;
                                        }
                                    })
                                    .or_insert(cand);
                            }
                        },
                    )?;
                    if let Some(e) = loop_err {
                        return Err(e);
                    }
                    Ok((acc, blk_buf, raw_chunk))
                },
            )
            .map(|res| res.map(|(acc, _, _)| acc))
            .try_reduce(TourneyMap::new, |mut a, b| {
                for (k, cand) in b {
                    a.entry(k)
                        .and_modify(|cur| {
                            if (cand.0, cand.1, cand.2, cand.3) < (cur.0, cur.1, cur.2, cur.3) {
                                *cur = cand;
                            }
                        })
                        .or_insert(cand);
                }
                Ok(a)
            })
    })?;
    let mut out = HashMap::with_capacity(merged.len());
    for (k, (_, _, _, _, stack)) in merged {
        out.insert(k, stack);
    }
    let arc = Arc::new(out);
    db.store_tourney_s0(sig, Arc::clone(&arc));
    Ok(Some(StageBaseStacks::ByTourney(arc)))
}

/// Lazily computes earliest `(timestamp_utc, hand_uid)` with `HAS_BOUNTY_ELIM` per Mystery Bounty
/// tournament (`hands.bin` + `tournament_hashes.bin` only — zero event/player decompression!).
pub(crate) fn resolve_mystery_bounty_starts(
    db: &Database,
    phase: Option<MysteryBountyPhase>,
    tombstoned: &HashSet<u32>,
    cancel: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<Option<MysteryBountyStarts>> {
    if phase.is_none() {
        return Ok(None);
    }
    if let Some(cached) = db.cached_mystery_bounty_starts() {
        return Ok(Some(cached));
    }
    let sig = db.db_snapshot_sig();
    let has_tombstones = !tombstoned.is_empty();
    let mb_bit = 1u32 << (GameFormat::MysteryBounty as u32);
    let cancel_flag = AtomicBool::new(false);

    let segs: Vec<&SegmentReader> = db
        .segments()
        .iter()
        .filter(|seg| {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                return false;
            }
            if hdr.n_hands == 0 || !seg.has_tournament_hashes() {
                return false;
            }
            hdr.format_mask == 0 || (hdr.format_mask & mb_bit) != 0
        })
        .collect();

    let scan_seg = |seg: &SegmentReader, acc: &mut HashMap<(u8, u64), (i64, u64)>| {
        for (li, h) in seg.hands().iter().enumerate() {
            if h.format != GameFormat::MysteryBounty as u8
                || (h.flags & hand_flags::HAS_BOUNTY_ELIM) == 0
            {
                continue;
            }
            if has_tombstones && tombstoned.contains(&h.upload_id) {
                continue;
            }
            let th = seg.tournament_hash(li as u32);
            if th == 0 {
                continue;
            }
            let cand = (h.timestamp_utc, h.hand_uid);
            acc.entry((h.room_id, th))
                .and_modify(|cur| {
                    if cand < *cur {
                        *cur = cand;
                    }
                })
                .or_insert(cand);
        }
    };

    let out: HashMap<(u8, u64), (i64, u64)> = if segs.len() > 8 {
        stats_pool().install(|| {
            segs.into_par_iter()
                .try_fold(
                    HashMap::<(u8, u64), (i64, u64)>::new,
                    |mut acc, seg| -> Result<_> {
                        if poll_cancel(&cancel_flag, cancel) {
                            return Err(StatsError::Cancelled);
                        }
                        scan_seg(seg, &mut acc);
                        Ok(acc)
                    },
                )
                .try_reduce(HashMap::new, |mut a, b| {
                    for (k, cand) in b {
                        a.entry(k)
                            .and_modify(|cur| {
                                if cand < *cur {
                                    *cur = cand;
                                }
                            })
                            .or_insert(cand);
                    }
                    Ok(a)
                })
        })?
    } else {
        let mut acc = HashMap::new();
        for seg in segs {
            if poll_cancel(&cancel_flag, cancel) {
                return Err(StatsError::Cancelled);
            }
            scan_seg(seg, &mut acc);
        }
        acc
    };
    let arc = Arc::new(out);
    db.store_mystery_bounty_starts(sig, Arc::clone(&arc));
    Ok(Some(arc))
}

/// Public lazy context reused by `pd-server` export paths so `stage_x` and `mystery_bounty_phase`
/// share the exact same snapshot-bound `Database` caches as stats and reports.
pub struct ExportStageMysteryCtx {
    stage_base: Option<StageBaseStacks>,
    mystery_starts: Option<MysteryBountyStarts>,
}

impl ExportStageMysteryCtx {
    #[inline]
    pub fn has_stage_x(&self) -> bool {
        self.stage_base.is_some()
    }

    #[inline]
    pub fn has_mystery_phase(&self) -> bool {
        self.mystery_starts.is_some()
    }
}

pub fn resolve_export_stage_mystery_ctx(
    db: &Database,
    subject: &Subject,
    filter: &CompiledFilter,
    tombstoned: &HashSet<u32>,
    cancel: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<ExportStageMysteryCtx> {
    let stage_base = resolve_stage_base_stacks(
        db,
        subject,
        filter.min_stage_x,
        filter.max_stage_x,
        tombstoned,
        cancel,
    )?;
    let mystery_starts =
        resolve_mystery_bounty_starts(db, filter.mystery_bounty_phase, tombstoned, cancel)?;
    Ok(ExportStageMysteryCtx {
        stage_base,
        mystery_starts,
    })
}

#[inline]
pub fn hand_passes_mystery_phase(
    ctx: &ExportStageMysteryCtx,
    seg: &SegmentReader,
    hand: &HandRec,
    local_idx: u32,
    filter: &CompiledFilter,
) -> bool {
    passes_mystery_phase_filter(ctx.mystery_starts.as_deref(), seg, hand, local_idx, filter)
}

#[inline]
pub fn hand_passes_stage_x(
    ctx: &ExportStageMysteryCtx,
    seg: &SegmentReader,
    hand: &HandRec,
    player: &PlayerHandRec,
    events: &[EventV2Rec],
    filter: &CompiledFilter,
) -> bool {
    if ctx.stage_base.is_none() {
        return true;
    }
    let avg = compute_avg_table_stack_units(player, events);
    passes_stage_x_filter(ctx.stage_base.as_ref(), seg, hand, player, avg, filter)
}

pub(crate) const ZERO_BOUNTIES: [Units; 16] = [0i64; 16];

/// Shared CSR bounty accessor ensuring identical missing-value semantics across
/// `eval_stats`, `inspect`, `drilldown`, and `pot_report` (`<= 256` and `> 256` hands):
/// returns `Some(&ZERO_BOUNTIES)` when `hand.has_bounty()` even if all seats carry `0`,
/// and `None` when the hand has no bounties or no stat requests opponent bounty fields.
#[inline]
pub(crate) fn csr_hand_bounties<'a>(
    needs_opp_bounty: bool,
    hand: &HandRec,
    csr_bounties: Option<&'a HashMap<u32, [Units; 16]>>,
    hand_local_idx: u32,
) -> Option<&'a [Units; 16]> {
    if needs_opp_bounty && hand.has_bounty() {
        Some(
            csr_bounties
                .and_then(|m| m.get(&hand_local_idx))
                .unwrap_or(&ZERO_BOUNTIES),
        )
    } else {
        None
    }
}

/// Shared Pool segment bounty accessor matching `csr_hand_bounties` semantics identically.
#[inline]
pub(crate) fn seg_hand_bounties<'a>(
    needs_opp_bounty: bool,
    hand: &HandRec,
    seg_bounties: Option<&'a [[Units; 16]]>,
    hand_local_idx: u32,
) -> Option<&'a [Units; 16]> {
    if needs_opp_bounty && hand.has_bounty() {
        Some(
            seg_bounties
                .and_then(|v| v.get(hand_local_idx as usize))
                .unwrap_or(&ZERO_BOUNTIES),
        )
    } else {
        None
    }
}

pub(crate) const BOUNTY_FORMAT_MASK: u32 = (1u32 << (GameFormat::Pko as u32))
    | (1u32 << (GameFormat::MysteryBounty as u32))
    | (1u32 << (GameFormat::BattleRoyale as u32))
    | (1u32 << (GameFormat::RocketDash as u32));

#[inline]
pub(crate) fn seg_may_have_bounties(seg: &SegmentReader) -> bool {
    let fm = seg.header().format_mask;
    fm == 0 || (fm & BOUNTY_FORMAT_MASK) != 0
}

/// Lazily builds per-hand `[bounty_units; 16]` for CSR scans when a stat references opponent bounty fields.
/// Uses cached peer reads for `<= 256` hands, or a single bitset-filtered sequential bulk pass for larger sets.
pub(crate) fn build_csr_hand_bounties(
    seg: &SegmentReader,
    recs: &[PlayerHandRec],
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
    cancel_flag: &AtomicBool,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<HashMap<u32, [Units; 16]>>> {
    if recs.is_empty() || !seg_may_have_bounties(seg) {
        return Ok(None);
    }
    let hands = seg.hands();
    if recs.len() <= 256 {
        let mut cache = HashMap::new();
        let mut out = HashMap::new();
        for r in recs {
            let h_local = r.hand_local_idx;
            if out.contains_key(&h_local) {
                continue;
            }
            let Some(h) = hands.get(h_local as usize) else {
                continue;
            };
            if !h.has_bounty() {
                continue;
            }
            let peers = seg.try_hand_players_ephemeral_cached_trusted(h_local, &mut cache)?;
            let mut arr = [0i64; 16];
            for p in peers {
                if has_tombstones && tombstoned.contains(&p.upload_id) {
                    continue;
                }
                if p.seat_idx < 16 {
                    arr[p.seat_idx as usize] = p.bounty_units;
                }
            }
            out.insert(h_local, arr);
        }
        return Ok(Some(out));
    }
    let n_hands = hands.len();
    let mut wanted = vec![0u64; (n_hands + 63) / 64];
    let mut any_bounty = false;
    for r in recs {
        let idx = r.hand_local_idx as usize;
        if idx < n_hands && hands[idx].has_bounty() {
            wanted[idx >> 6] |= 1u64 << (idx & 63);
            any_bounty = true;
        }
    }
    if !any_bounty {
        return Ok(None);
    }
    let mut out: HashMap<u32, [Units; 16]> = HashMap::new();
    let mut blk_buf = Vec::new();
    let mut raw_chunk = Vec::new();
    let mut cancelled = false;
    seg.for_each_player_block_bulk_cancellable(
        Some(cancel_flag),
        &mut blk_buf,
        &mut raw_chunk,
        |blk| {
            if cancelled || is_cancelled() {
                cancelled = true;
                return;
            }
            for p in blk {
                if has_tombstones && tombstoned.contains(&p.upload_id) {
                    continue;
                }
                let idx = p.hand_local_idx as usize;
                if idx < n_hands
                    && (wanted[idx >> 6] & (1u64 << (idx & 63))) != 0
                    && p.seat_idx < 16
                    && p.bounty_units > 0
                {
                    out.entry(p.hand_local_idx).or_insert([0i64; 16])[p.seat_idx as usize] =
                        p.bounty_units;
                }
            }
        },
    )?;
    if cancelled {
        return Err(StatsError::Cancelled);
    }
    Ok(Some(out))
}

/// Lazily populates a segment-indexed `Vec<[Units; 16]>` of seat bounties for bulk pool scans
/// (works accurately even across cohort/position filters because every seat is collected before filtering).
pub(crate) fn build_pool_seg_bounties(
    seg: &SegmentReader,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
    cancel_flag: &AtomicBool,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Vec<[Units; 16]>>> {
    if !seg_may_have_bounties(seg) {
        return Ok(None);
    }
    let hands = seg.hands();
    let n_hands = hands.len();
    if n_hands == 0 {
        return Ok(None);
    }
    let mut out = vec![[0i64; 16]; n_hands];
    let mut blk_buf = Vec::new();
    let mut raw_chunk = Vec::new();
    let mut cancelled = false;
    seg.for_each_player_block_bulk_cancellable(
        Some(cancel_flag),
        &mut blk_buf,
        &mut raw_chunk,
        |blk| {
            if cancelled || is_cancelled() {
                cancelled = true;
                return;
            }
            for p in blk {
                if has_tombstones && tombstoned.contains(&p.upload_id) {
                    continue;
                }
                let idx = p.hand_local_idx as usize;
                if idx < n_hands
                    && hands[idx].has_bounty()
                    && p.seat_idx < 16
                    && p.bounty_units > 0
                {
                    out[idx][p.seat_idx as usize] = p.bounty_units;
                }
            }
        },
    )?;
    if cancelled {
        return Err(StatsError::Cancelled);
    }
    Ok(Some(out))
}
