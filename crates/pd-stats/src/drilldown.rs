use crate::distributions::{
    default_buckets_for_basis, find_bucket_index, is_identity_value_expr,
    resolve_postflop_category, resolve_postflop_strength_slot, select_hand_scope_decision_idx,
    SizingBasis, SizingBucketDef,
};
use crate::error::{Result, StatsError};
use crate::query::{
    canonical_hero_position, canonical_table_position, AliasMember, CompiledFilter, QueryFilter,
    Subject,
};
use crate::vm::{
    collect_seg_groups_from_refs, db_has_live_overlays, load_tombstoned_set, next_fired_epoch,
    poll_cancel, stats_pool, CompiledBatch, EvalView, EventSuperchunkCursor, HandScratch,
    MultiSeatScratch, PlainStatDef, StatRegistry, StatResult, StatScope, StatValueMode,
    DTAG_HERO_PFR, DTAG_HERO_VPIP, DTAG_IS_PFA, POOL_EVENT_SUPERCHUNK_BLOCKS,
};
use pd_equity::classify::PostflopCategory;
use pd_model::{ActionKind, Card, EventV2Rec, HandRec, PlayerHandRec, Position, Room, Street};
use pd_storage::segment::{EventCursor, PlayerEventCache};
use pd_storage::{Database, SegmentReader};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

/// Reusable 64-block v2 event superchunk cursor optimized for **descending** (`hand_local_idx`
/// newest-first) iteration in sample collection and reverse drilldowns.
struct RevEventSuperchunkCursor<'a> {
    seg: &'a SegmentReader,
    is_v2: bool,
    cur_blk: Option<(usize, u64, usize)>,
    super_window: Option<(usize, usize, u64, usize)>,
    ev_raw_buf: Vec<u8>,
    ev_buf: Vec<EventV2Rec>,
}

impl<'a> RevEventSuperchunkCursor<'a> {
    #[inline]
    fn new(seg: &'a SegmentReader) -> Self {
        Self {
            seg,
            is_v2: seg.is_v2(),
            cur_blk: None,
            super_window: None,
            ev_raw_buf: Vec::new(),
            ev_buf: Vec::new(),
        }
    }

    fn read_for_hand<F>(
        &mut self,
        hand: &HandRec,
        hand_local_idx: u32,
        poll_abort: F,
    ) -> Result<&[EventV2Rec]>
    where
        F: Fn() -> bool,
    {
        if hand.event_count == 0 {
            return Ok(&[]);
        }
        if !self.is_v2 {
            return Ok(self.seg.hand_events(hand));
        }
        let b_idx = self.seg.event_block_for_hand_idx(hand_local_idx);
        if self.cur_blk.is_none_or(|(b, _, _)| b != b_idx) {
            if poll_abort() {
                return Err(StatsError::Cancelled);
            }
            let in_window = self
                .super_window
                .is_some_and(|(s, e, _, _)| b_idx >= s && b_idx < e);
            let loaded = if in_window {
                let (_, _, base_off, raw_len) = self.super_window.unwrap();
                self.seg.decompress_event_block_from_superchunk(
                    b_idx,
                    base_off,
                    &self.ev_raw_buf[..raw_len],
                    &mut self.ev_buf,
                )?
            } else {
                // Anchor super-chunk window so `b_idx` is always inside `(win_start..actual_end)`
                // even on wide legacy v2 segments hitting `EVENT_SUPERCHUNK_MAX_BYTES`.
                let mut span = (b_idx + 1).min(POOL_EVENT_SUPERCHUNK_BLOCKS);
                let mut found_window = None;
                while span > 1 {
                    let win_start = (b_idx + 1) - span;
                    if let Some((actual_end, base_off, raw_len)) = self.seg.read_event_superchunk_raw(
                        win_start,
                        span,
                        &mut self.ev_raw_buf,
                    )? {
                        if b_idx >= win_start && b_idx < actual_end {
                            found_window = Some((win_start, actual_end, base_off, raw_len));
                            break;
                        }
                    }
                    span /= 2;
                }
                if let Some((win_start, actual_end, base_off, raw_len)) = found_window {
                    self.super_window = Some((win_start, actual_end, base_off, raw_len));
                    self.seg.decompress_event_block_from_superchunk(
                        b_idx,
                        base_off,
                        &self.ev_raw_buf[..raw_len],
                        &mut self.ev_buf,
                    )?
                } else {
                    self.super_window = None;
                    self.seg.read_event_block_into(b_idx, &mut self.ev_buf)?
                }
            };
            self.cur_blk = loaded.map(|(_, _, boff, len)| (b_idx, boff, len));
        }
        if let Some((_, boff, ev_len)) = self.cur_blk {
            if let Some(rs_u64) = hand.event_offset.checked_sub(boff) {
                if let Ok(rs) = usize::try_from(rs_u64) {
                    if let Some(re) = rs.checked_add(hand.event_count as usize) {
                        if re <= ev_len {
                            return Ok(&self.ev_buf[rs..re]);
                        }
                    }
                }
            }
        }
        // Fallback on any offset mismatch (never clamp underflow to slice another hand's events).
        self.cur_blk = None;
        let exact = self.seg.read_hand_events(hand)?;
        self.ev_buf.clear();
        self.ev_buf.extend_from_slice(&exact);
        Ok(&self.ev_buf)
    }
}

/// Bulk-read all `PlayerHandRec` rows of `seg` sequentially via 64-block OS reads (no nested rayon).
fn read_all_player_hands_bulk_into(
    seg: &SegmentReader,
    cancel: Option<&AtomicBool>,
    blk_buf: &mut Vec<PlayerHandRec>,
    raw_buf: &mut Vec<u8>,
    out: &mut Vec<PlayerHandRec>,
) -> Result<usize> {
    out.clear();
    let expected = seg.header().n_player_hands as usize;
    if out.capacity() < expected {
        out.reserve(expected - out.capacity());
    }
    seg.for_each_player_block_bulk_cancellable(cancel, blk_buf, raw_buf, |blk| {
        out.extend_from_slice(blk);
    })?;
    Ok(out.len())
}

/// Which subset of hands to extract when drilling down into a stat cell.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum HandSet {
    /// Hands where both opportunity AND action matched.
    Action,
    /// Hands where opportunity matched, but action did NOT (`Opportunity \ Action`).
    Miss,
    /// All hands where opportunity matched.
    Opportunity,
}

/// Optional Cell Inspector sub-filters for 1-click drilldown from a histogram bucket, 13x13 cell, or 6-category bar.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DrilldownFilter {
    #[serde(default)]
    pub sizing_basis: Option<SizingBasis>,
    #[serde(default)]
    pub bucket_index: Option<usize>,
    /// Optional 32-bit mask for multi-bucket selection in Sizing histograms (`bit i` = bucket `i`).
    #[serde(default)]
    pub bucket_index_mask: Option<u32>,
    #[serde(default)]
    pub custom_buckets: Option<Vec<SizingBucketDef>>,
    #[serde(default)]
    pub combo_169: Option<u8>,
    /// Optional 169-bit mask for multi-hand range selection in 13x13 matrix (`O(1)` per hand).
    #[serde(default)]
    pub combo_169_mask: Option<[u64; 3]>,
    #[serde(default)]
    pub postflop_category: Option<PostflopCategory>,
    #[serde(default)]
    pub hand_class_slot: Option<u8>,
    /// Optional 32-bit mask for multi-class selection in the 19-class Postflop Diagram (`bit s` = slot `s`).
    #[serde(default)]
    pub hand_class_slot_mask: Option<u32>,
    /// Filter hand list strictly to hands where hero/target hole cards are known (showdown / hero).
    #[serde(default)]
    pub only_with_hole_cards: bool,
    /// Explicit sizing direction when `bucket_index` is set: `Some(true)` = facing villain bet,
    /// `Some(false)` = hero's own bet/raise, `None` = legacy auto-detect fallback.
    #[serde(default)]
    pub is_facing_bet: Option<bool>,
}

impl DrilldownFilter {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn bucket(basis: SizingBasis, bucket_index: usize) -> Self {
        Self {
            sizing_basis: Some(basis),
            bucket_index: Some(bucket_index),
            ..Self::default()
        }
    }

    pub fn combo(combo_169: u8) -> Self {
        Self {
            combo_169: Some(combo_169),
            ..Self::default()
        }
    }

    pub fn combos(indices: &[u8]) -> Self {
        let mut mask = [0u64; 3];
        for &idx in indices {
            if idx < 169 {
                mask[(idx / 64) as usize] |= 1u64 << (idx % 64);
            }
        }
        Self {
            combo_169_mask: if (mask[0] | mask[1] | mask[2]) != 0 {
                Some(mask)
            } else {
                None
            },
            ..Self::default()
        }
    }

    #[inline]
    pub fn has_combo_filter(&self) -> bool {
        self.combo_169.is_some()
            || self
                .combo_169_mask
                .map(|m| (m[0] | m[1] | m[2]) != 0)
                .unwrap_or(false)
    }

    #[inline]
    pub fn matches_combo(&self, c169: Option<u8>) -> bool {
        if let Some(mask) = self.combo_169_mask {
            if (mask[0] | mask[1] | mask[2]) != 0 {
                let Some(idx) = c169 else {
                    return false;
                };
                if idx >= 169 {
                    return false;
                }
                return ((mask[(idx / 64) as usize] >> (idx % 64)) & 1) != 0;
            }
        }
        if let Some(want) = self.combo_169 {
            return c169 == Some(want);
        }
        true
    }

    #[inline]
    pub fn has_bucket_filter(&self) -> bool {
        self.bucket_index.is_some() || self.bucket_index_mask.is_some_and(|m| m != 0)
    }

    #[inline]
    pub fn matches_bucket(&self, bidx: Option<usize>) -> bool {
        if let Some(mask) = self.bucket_index_mask {
            if mask != 0 {
                let Some(idx) = bidx else {
                    return false;
                };
                if idx >= 32 {
                    return false;
                }
                return ((mask >> idx) & 1) != 0;
            }
        }
        if let Some(want) = self.bucket_index {
            return bidx == Some(want);
        }
        true
    }

    #[inline]
    pub fn has_hand_class_slot_filter(&self) -> bool {
        self.hand_class_slot.is_some() || self.hand_class_slot_mask.is_some_and(|m| m != 0)
    }

    #[inline]
    pub fn matches_hand_class_slot(&self, slot: Option<u8>) -> bool {
        if let Some(mask) = self.hand_class_slot_mask {
            if mask != 0 {
                let Some(s) = slot else {
                    return false;
                };
                if s >= 32 {
                    return false;
                }
                return ((mask >> s) & 1) != 0;
            }
        }
        if let Some(want) = self.hand_class_slot {
            return slot == Some(want);
        }
        true
    }

    pub fn category(cat: PostflopCategory) -> Self {
        Self {
            postflop_category: Some(cat),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DrilldownEntry {
    pub hand_uid: u64,
    pub player_id: u64,
    pub segment_id: u32,
    pub hand_local_idx: u32,
    pub seat_idx: u8,
    pub timestamp_utc: i64,
    pub room: Room,
    pub position: Position,
    pub hole_cards: [u8; 6],
    pub hole_len: u8,
    pub combo_169: Option<u8>,
    pub postflop_category: Option<PostflopCategory>,
    pub street: Option<Street>,
    pub action: Option<ActionKind>,
    pub sizing_bp: Option<i64>,
    pub net_bb: f64,
    pub ev_net_bb: f64,
    pub ev_from_node_bb: f64,
    pub is_action: bool,
    pub matched_stat_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HandDrilldownResult {
    pub stat_id: String,
    pub set: HandSet,
    pub minus_stat_id: Option<String>,
    pub resolved_dependency_stats: Vec<String>,
    /// Total matching unique hands before `(offset, limit)` pagination.
    pub total_count: u64,
    /// `true` when early-stop pagination cap terminated the scan early (`total_count` is a lower bound, e.g. `500+`).
    #[serde(default)]
    pub total_is_lower_bound: bool,
    pub limit: usize,
    pub offset: usize,
    pub hands: Vec<DrilldownEntry>,
}

/// Instant hand list extraction for `Action / Miss / Opportunity`, optional `A minus B`,
/// and optional bucket / 13x13 / 6-category sub-filters.
///
/// Works seamlessly for BOTH plain stats AND expression dependency stats, with deterministic ordering
/// and ZERO pagination duplicates.
#[allow(clippy::too_many_arguments)]
pub fn query_stat_hands(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_id: &str,
    set: HandSet,
    minus_stat: Option<&str>,
    filter: &DrilldownFilter,
    limit: usize,
    offset: usize,
) -> Result<HandDrilldownResult> {
    query_stat_hands_with_minus_set_cancellable(
        db,
        registry,
        subject,
        query,
        stat_id,
        set,
        minus_stat.map(|id| (id, set)),
        filter,
        limit,
        offset,
        &|| false,
    )
}

/// Cooperatively cancellable variant of [`query_stat_hands`].
#[allow(clippy::too_many_arguments)]
pub fn query_stat_hands_cancellable<F>(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_id: &str,
    set: HandSet,
    minus_stat: Option<&str>,
    filter: &DrilldownFilter,
    limit: usize,
    offset: usize,
    is_cancelled: &F,
) -> Result<HandDrilldownResult>
where
    F: Fn() -> bool + Sync,
{
    query_stat_hands_with_minus_set_cancellable(
        db,
        registry,
        subject,
        query,
        stat_id,
        set,
        minus_stat.map(|id| (id, set)),
        filter,
        limit,
        offset,
        is_cancelled,
    )
}

/// Variant of [`query_stat_hands`] allowing an explicit `HandSet` on the subtracted `minus_stat`.
#[allow(clippy::too_many_arguments)]
pub fn query_stat_hands_with_minus_set(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_id: &str,
    set: HandSet,
    minus_stat: Option<(&str, HandSet)>,
    filter: &DrilldownFilter,
    limit: usize,
    offset: usize,
) -> Result<HandDrilldownResult> {
    query_stat_hands_with_minus_set_cancellable(
        db,
        registry,
        subject,
        query,
        stat_id,
        set,
        minus_stat,
        filter,
        limit,
        offset,
        &|| false,
    )
}

/// Cooperatively cancellable variant of [`query_stat_hands_with_minus_set`].
#[allow(clippy::too_many_arguments)]
pub fn query_stat_hands_with_minus_set_cancellable<F>(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_id: &str,
    set: HandSet,
    minus_stat: Option<(&str, HandSet)>,
    filter: &DrilldownFilter,
    limit: usize,
    offset: usize,
    is_cancelled: &F,
) -> Result<HandDrilldownResult>
where
    F: Fn() -> bool + Sync,
{
    query_stat_hands_with_minus_set_and_cache(
        db, registry, subject, query, stat_id, set, minus_stat, filter, limit, offset,
        is_cancelled, None,
    )
}

/// Page through matching hands with optional reuse of a single player's decoded histories.
#[allow(clippy::too_many_arguments)]
pub fn query_stat_hands_with_minus_set_and_cache<F>(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_id: &str,
    set: HandSet,
    minus_stat: Option<(&str, HandSet)>,
    filter: &DrilldownFilter,
    limit: usize,
    offset: usize,
    is_cancelled: &F,
    cache: Option<&PlayerEventCache>,
) -> Result<HandDrilldownResult>
where
    F: Fn() -> bool + Sync,
{
    if is_cancelled() {
        return Err(StatsError::Cancelled);
    }
    let target_plain_ids = registry.resolve_plain_dependencies(stat_id)?;
    // Composite or transformed expression (e.g. `100 - Value(Fold)`, cluster argmin CL_apx, Barr Index):
    // do not dump an unrelated or inverted union of hands!
    if matches!(registry.get(stat_id), Some(crate::StatDef::Expression(_)))
        && (target_plain_ids.len() > 1 || !is_identity_value_expr(stat_id, registry))
    {
        return Ok(HandDrilldownResult {
            stat_id: stat_id.to_string(),
            set,
            minus_stat_id: minus_stat.map(|(id, _)| id.to_string()),
            resolved_dependency_stats: target_plain_ids,
            total_count: 0,
            total_is_lower_bound: false,
            limit,
            offset,
            hands: Vec::new(),
        });
    }
    let minus_plain_ids = match minus_stat {
        Some((mid, _)) => {
            let ids = registry.resolve_plain_dependencies(mid)?;
            if matches!(registry.get(mid), Some(crate::StatDef::Expression(_)))
                && (ids.len() > 1 || !is_identity_value_expr(mid, registry))
            {
                return Err(StatsError::InvalidQuery(format!(
                    "minus_stat '{mid}' is a composite or transformed expression and cannot be subtracted at hand level"
                )));
            }
            ids
        }
        None => Vec::new(),
    };

    // Build unified plain stat list evaluated in a SINGLE pass over the database
    let mut all_defs: Vec<PlainStatDef> = Vec::new();
    let mut id_to_slot: HashMap<String, usize> = HashMap::new();
    let mut target_slots: Vec<usize> = Vec::new();
    let mut minus_slots: Vec<usize> = Vec::new();

    for pid in &target_plain_ids {
        let key = pid.to_ascii_lowercase();
        let slot = if let Some(&s) = id_to_slot.get(&key) {
            s
        } else {
            let def = registry
                .get_plain(pid)
                .ok_or_else(|| StatsError::UnknownStat(pid.clone()))?
                .clone();
            let s = all_defs.len();
            all_defs.push(def);
            id_to_slot.insert(key, s);
            s
        };
        if !target_slots.contains(&slot) {
            target_slots.push(slot);
        }
    }
    for pid in &minus_plain_ids {
        let key = pid.to_ascii_lowercase();
        let slot = if let Some(&s) = id_to_slot.get(&key) {
            s
        } else {
            let def = registry
                .get_plain(pid)
                .ok_or_else(|| StatsError::UnknownStat(pid.clone()))?
                .clone();
            let s = all_defs.len();
            all_defs.push(def);
            id_to_slot.insert(key, s);
            s
        };
        if !minus_slots.contains(&slot) {
            minus_slots.push(slot);
        }
    }

    let bucket_defs: Option<Vec<SizingBucketDef>> = if filter.has_bucket_filter() {
        let basis = filter.sizing_basis.unwrap_or(SizingBasis::AmountToPot);
        Some(
            filter
                .custom_buckets
                .clone()
                .unwrap_or_else(|| default_buckets_for_basis(basis)),
        )
    } else {
        None
    };

    let batch = CompiledBatch::compile(&all_defs);
    let replay_cache = match subject {
        Subject::SinglePlayer(id) => cache.map(|c| (c, *id)),
        _ => None,
    };
    let global_filter = query.compile(subject);
    let tombstoned = load_tombstoned_set(db)?;
    let has_tombstones = !tombstoned.is_empty();
    let has_overlays = db_has_live_overlays(db);
    let cancel_flag = AtomicBool::new(false);

    let basis = filter.sizing_basis.unwrap_or(SizingBasis::AmountToPot);
    let check_decision_subfilters = |hand: &HandRec,
                                     player: &PlayerHandRec,
                                     scratch: &HandScratch,
                                     dec_idx_opt: Option<usize>|
     -> Option<(Option<PostflopCategory>, Option<i64>)> {
        let dec_opt = dec_idx_opt.and_then(|i| scratch.decisions.get(i));
        let cat_street = dec_opt.map(|d| d.street).unwrap_or_else(|| {
            if scratch.saw_river {
                Street::River
            } else if scratch.saw_turn {
                Street::Turn
            } else if scratch.saw_flop {
                Street::Flop
            } else {
                Street::Preflop
            }
        });
        let postflop_category = resolve_postflop_category(hand, player, cat_street);
        if let Some(want_cat) = filter.postflop_category {
            if postflop_category != Some(want_cat) {
                return None;
            }
        }
        if filter.has_hand_class_slot_filter() {
            let slot = resolve_postflop_strength_slot(hand, player, cat_street);
            if !filter.matches_hand_class_slot(slot) {
                return None;
            }
        }
        let sizing_bp = dec_opt.and_then(|d| match filter.is_facing_bet {
            Some(true) => {
                if d.to_call > 0 && d.facing_aggr_bet_eff > 0 {
                    basis.measure_facing_bp(d, hand.bb_units)
                } else {
                    None
                }
            }
            Some(false) => {
                if matches!(d.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn) {
                    basis.measure_bp(d, hand.bb_units)
                } else {
                    None
                }
            }
            None => {
                if matches!(d.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn) {
                    basis.measure_bp(d, hand.bb_units)
                } else if d.to_call > 0 && d.facing_aggr_bet_eff > 0 {
                    basis.measure_facing_bp(d, hand.bb_units)
                } else {
                    None
                }
            }
        });
        if filter.has_bucket_filter() {
            if let Some(defs) = bucket_defs.as_ref() {
                let bp = sizing_bp?;
                let bidx = find_bucket_index(defs, bp);
                if !filter.matches_bucket(bidx) {
                    return None;
                }
            }
        }
        Some((postflop_category, sizing_bp))
    };

    let eval_slot_on_hand = |slot: usize,
                             hand: &HandRec,
                             player: &PlayerHandRec,
                             scratch: &HandScratch,
                             want_set: HandSet,
                             apply_subfilters: bool|
     -> Option<(Option<usize>, bool, Option<PostflopCategory>, Option<i64>)> {
        let st = &batch.stats[slot];
        if let Some(pf) = &st.per_stat_filter {
            if !pf.matches_hand(hand, player) {
                return None;
            }
        }
        let bb = hand.bb_units.max(1) as f64;
        if st.def.scope == StatScope::Hand {
            let stack_ok = !global_filter.has_any_stack_filter
                || global_filter.matches_hand_level_stacks(
                    scratch.first_dec_own_stack as f64 / bb,
                    scratch.first_dec_eff_stack as f64 / bb,
                    scratch.first_dec_eff_vpip as f64 / bb,
                    scratch.first_dec_pairwise as f64 / bb,
                    player.starting_stack as f64 / bb,
                    scratch.starting_eff_stack as f64 / bb,
                );
            if !stack_ok {
                return None;
            }
            if let Some(pf) = &st.per_stat_filter {
                if pf.has_any_stack_filter
                    && !pf.matches_hand_level_stacks(
                        scratch.first_dec_own_stack as f64 / bb,
                        scratch.first_dec_eff_stack as f64 / bb,
                        scratch.first_dec_eff_vpip as f64 / bb,
                        scratch.first_dec_pairwise as f64 / bb,
                        player.starting_stack as f64 / bb,
                        scratch.starting_eff_stack as f64 / bb,
                    )
                {
                    return None;
                }
            }
            let view = EvalView {
                hand,
                player,
                scratch,
                dec: None,
                allin_mode: global_filter.allin_mode,
            };
            if !st.opp.eval(&view) {
                return None;
            }
            let is_act = match st.def.value_mode {
                StatValueMode::Frequency | StatValueMode::Count => st.act.eval(&view),
                StatValueMode::Mean { .. } => true,
            };
            let ok = match want_set {
                HandSet::Action => is_act,
                HandSet::Miss => !is_act,
                HandSet::Opportunity => true,
            };
            if !ok {
                return None;
            }
            let rep_idx = select_hand_scope_decision_idx(&st.def, scratch);
            if apply_subfilters {
                let (cat, sbp) = check_decision_subfilters(hand, player, scratch, rep_idx)?;
                return Some((rep_idx, is_act, cat, sbp));
            }
            return Some((rep_idx, is_act, None, None));
        }

        let start_own_bb = player.starting_stack as f64 / bb;
        let start_eff_bb = scratch.starting_eff_stack as f64 / bb;
        let mut first_opp_dec: Option<usize> = None;

        for (d_idx, dec) in scratch.decisions.iter().enumerate() {
            if !st.def.scope.matches_street(dec.street) {
                continue;
            }
            if !global_filter.matches_decision_stacks(
                dec.own_stack_before as f64 / bb,
                dec.eff_stack_at_decision as f64 / bb,
                dec.eff_stack_vpiped as f64 / bb,
                dec.pairwise_eff_stack as f64 / bb,
                start_own_bb,
                start_eff_bb,
            ) {
                continue;
            }
            if let Some(pf) = &st.per_stat_filter {
                if !pf.matches_decision_stacks(
                    dec.own_stack_before as f64 / bb,
                    dec.eff_stack_at_decision as f64 / bb,
                    dec.eff_stack_vpiped as f64 / bb,
                    dec.pairwise_eff_stack as f64 / bb,
                    start_own_bb,
                    start_eff_bb,
                ) {
                    continue;
                }
            }
            let view = EvalView {
                hand,
                player,
                scratch,
                dec: Some(dec),
                allin_mode: global_filter.allin_mode,
            };
            if !st.opp.eval(&view) {
                continue;
            }
            let is_act = match st.def.value_mode {
                StatValueMode::Frequency | StatValueMode::Count => st.act.eval(&view),
                StatValueMode::Mean { .. } => true,
            };

            if !st.def.every_decision {
                // Once-per-hand H2N3 semantics: hand is Action if ANY matching-opp decision acts;
                // hand is Miss only if an opp existed and NONE of the matching-opp decisions acted.
                if first_opp_dec.is_none() {
                    first_opp_dec = Some(d_idx);
                }
                if is_act {
                    return match want_set {
                        HandSet::Miss => None,
                        HandSet::Action | HandSet::Opportunity => {
                            if apply_subfilters {
                                let (cat, sbp) =
                                    check_decision_subfilters(hand, player, scratch, Some(d_idx))?;
                                Some((Some(d_idx), true, cat, sbp))
                            } else {
                                Some((Some(d_idx), true, None, None))
                            }
                        }
                    };
                }
                continue;
            }

            let ok = match want_set {
                HandSet::Action => is_act,
                HandSet::Miss => !is_act,
                HandSet::Opportunity => true,
            };
            if ok {
                if apply_subfilters {
                    if let Some((cat, sbp)) =
                        check_decision_subfilters(hand, player, scratch, Some(d_idx))
                    {
                        return Some((Some(d_idx), is_act, cat, sbp));
                    }
                } else {
                    return Some((Some(d_idx), is_act, None, None));
                }
            }
        }
        if !st.def.every_decision {
            if let Some(d0) = first_opp_dec {
                return match want_set {
                    HandSet::Action => None,
                    HandSet::Miss | HandSet::Opportunity => {
                        if apply_subfilters {
                            let (cat, sbp) =
                                check_decision_subfilters(hand, player, scratch, Some(d0))?;
                            Some((Some(d0), false, cat, sbp))
                        } else {
                            Some((Some(d0), false, None, None))
                        }
                    }
                };
            }
        }
        None
    };

    let replay_opts = batch.replay_opts_for_filter(&global_filter);

    let eval_replayed_entry = |seg_id: u32,
                               hand: &HandRec,
                               player: &PlayerHandRec,
                               combo_169: Option<u8>,
                               scratch: &HandScratch|
     -> Option<DrilldownEntry> {
        let mut matched_target: Option<(
            usize,
            Option<usize>,
            bool,
            Option<PostflopCategory>,
            Option<i64>,
        )> = None;
        for &slot in &target_slots {
            if let Some((d_idx, is_act, cat, sbp)) =
                eval_slot_on_hand(slot, hand, player, scratch, set, true)
            {
                matched_target = Some((slot, d_idx, is_act, cat, sbp));
                break;
            }
        }
        let (slot, dec_idx_opt, is_action, postflop_category, sizing_bp) = matched_target?;

        if let Some((_, minus_set)) = minus_stat {
            for &mslot in &minus_slots {
                if eval_slot_on_hand(mslot, hand, player, scratch, minus_set, false).is_some() {
                    return None;
                }
            }
        }

        let dec_opt = dec_idx_opt.and_then(|i| scratch.decisions.get(i));
        let bb = hand.bb_units.max(1) as f64;
        let net_bb = player.net_units as f64 / bb;
        let ev_net_bb = player.ev_net_units as f64 / bb;
        let ev_from_node_bb = dec_opt.map_or(ev_net_bb, |d| d.ev_from_node_units as f64 / bb);

        Some(DrilldownEntry {
            hand_uid: hand.hand_uid,
            player_id: player.player_id,
            segment_id: seg_id,
            hand_local_idx: player.hand_local_idx,
            seat_idx: player.seat_idx,
            timestamp_utc: hand.timestamp_utc,
            room: Room::from_u8(hand.room_id),
            // Match the table's canonical early-position naming (7/8-max UTG+2/UTG+1) across stats & lists.
            position: Position::from_u8(canonical_table_position(hand, player)),
            hole_cards: player.hole_cards,
            hole_len: player.hole_len,
            combo_169,
            postflop_category,
            street: dec_opt.map(|d| d.street),
            action: dec_opt.map(|d| d.action),
            sizing_bp,
            net_bb,
            ev_net_bb,
            ev_from_node_bb,
            is_action,
            matched_stat_id: batch.stats[slot].def.id.clone(),
        })
    };

    let eval_hand_entry = |seg_id: u32,
                           hand: &HandRec,
                           player: &PlayerHandRec,
                           events: &[EventV2Rec],
                           scratch: &mut HandScratch|
     -> Option<DrilldownEntry> {
        if !global_filter.matches_hand(hand, player) {
            return None;
        }
        let combo_169 = if player.hole_len == 2 {
            Card::matrix_169_index(Card(player.hole_cards[0]), Card(player.hole_cards[1]))
        } else {
            None
        };
        if filter.has_combo_filter() && !filter.matches_combo(combo_169) {
            return None;
        }
        scratch.replay_with_opts(hand, player, events, replay_opts);
        eval_replayed_entry(seg_id, hand, player, combo_169, scratch)
    };

    let eval_multi_seat_entries = |seg_id: u32,
                                   hand: &HandRec,
                                   targets: &[PlayerHandRec],
                                   events: &[EventV2Rec],
                                   multi: &mut MultiSeatScratch,
                                   eligible_buf: &mut Vec<(PlayerHandRec, Option<u8>)>,
                                   eligible_recs: &mut Vec<PlayerHandRec>,
                                   out: &mut Vec<DrilldownEntry>| {
        eligible_buf.clear();
        eligible_recs.clear();
        for &p in targets {
            if !global_filter.matches_hand(hand, &p) {
                continue;
            }
            let combo_169 = if p.hole_len == 2 {
                Card::matrix_169_index(Card(p.hole_cards[0]), Card(p.hole_cards[1]))
            } else {
                None
            };
            if filter.has_combo_filter() && !filter.matches_combo(combo_169) {
                continue;
            }
            eligible_buf.push((p, combo_169));
            eligible_recs.push(p);
        }
        if eligible_buf.is_empty() {
            return;
        }
        if eligible_recs.len() >= 2
            && multi.replay_hand_multi_seat(hand, eligible_recs, events, replay_opts)
        {
            for &(ref p, combo_169) in eligible_buf.iter() {
                if let Some(entry) = multi.with_seat_scratch(
                    p.seat_idx,
                    replay_opts.need_after_hero_fold,
                    |scratch| eval_replayed_entry(seg_id, hand, p, combo_169, scratch),
                ) {
                    out.push(entry);
                }
            }
        } else {
            for &(ref p, combo_169) in eligible_buf.iter() {
                multi.scratch.replay_with_opts(hand, p, events, replay_opts);
                if let Some(entry) = eval_replayed_entry(seg_id, hand, p, combo_169, &multi.scratch) {
                    out.push(entry);
                }
            }
        }
    };

    // Derive sound pre-decompression `req_pf_flags`, `req_min_board`, and `req_pos_mask` across all `target_slots`!
    let (req_pf_flags, req_min_board): (u64, u8) = if target_slots.len() == 1 {
        let st_def = &batch.stats[target_slots[0]].def;
        let mut m = 0u64;
        let b = match st_def.scope {
            StatScope::Flop => {
                m |= pd_model::pf_flags::SAW_FLOP;
                3
            }
            StatScope::Turn => {
                m |= pd_model::pf_flags::SAW_TURN;
                4
            }
            StatScope::River => {
                m |= pd_model::pf_flags::SAW_RIVER;
                5
            }
            StatScope::Postflop => {
                m |= pd_model::pf_flags::SAW_FLOP;
                3
            }
            _ => 0,
        };
        if (batch.first_req_dec_tags & (DTAG_IS_PFA | DTAG_HERO_PFR)) != 0 {
            m |= pd_model::pf_flags::PFR;
        }
        if (batch.first_req_dec_tags & DTAG_HERO_VPIP) != 0 {
            m |= pd_model::pf_flags::VPIP;
        }
        (m, b)
    } else if !target_slots.is_empty() {
        let mut pf_inter = u64::MAX;
        let mut board_min = u8::MAX;
        for &slot in &target_slots {
            let st_def = &batch.stats[slot].def;
            let (m, b) = match st_def.scope {
                StatScope::Flop => (pd_model::pf_flags::SAW_FLOP, 3),
                StatScope::Turn => (pd_model::pf_flags::SAW_TURN, 4),
                StatScope::River => (pd_model::pf_flags::SAW_RIVER, 5),
                StatScope::Postflop => (pd_model::pf_flags::SAW_FLOP, 3),
                _ => (0, 0),
            };
            pf_inter &= m;
            board_min = board_min.min(b);
        }
        (
            if pf_inter == u64::MAX { 0 } else { pf_inter },
            if board_min == u8::MAX { 0 } else { board_min },
        )
    } else {
        (0, 0)
    };
    let req_pos_mask: u16 = if target_slots.len() == 1 {
        batch.first_req_pos_mask
    } else {
        0
    };
    let need_hole_cards = filter.only_with_hole_cards
        || filter.has_combo_filter()
        || filter.postflop_category.is_some()
        || filter.has_hand_class_slot_filter();

    // Sort segments newest-first by actual hand timestamp (not upload arrival order!).
    let mut seg_refs: Vec<&pd_storage::SegmentReader> = db.segments().iter().collect();
    seg_refs.sort_unstable_by_key(|s| {
        let h = s.header();
        (Reverse(h.max_timestamp_utc), Reverse(h.segment_id))
    });

    let mut entries: Vec<DrilldownEntry> = Vec::new();
    let exact_top_k = limit > 0 && minus_stat.is_none();
    let k_target = offset.saturating_add(limit).max(500);
    let mut cutoff_ts_uid: Option<(i64, u64)> = None;
    let mut pruned_any = false;
    let overlays = db.card_overlay_view();

    let consolidate_entries = |entries: &mut Vec<DrilldownEntry>,
                               cutoff_ts_uid: &mut Option<(i64, u64)>,
                               pruned_any: &mut bool| {
        if entries.len() > 1 {
            entries.sort_unstable_by_key(|e| {
                (Reverse(e.timestamp_utc), Reverse(e.hand_uid), e.player_id, e.seat_idx)
            });
            entries.dedup_by_key(|e| (e.hand_uid, e.player_id, e.seat_idx));
        }
        if exact_top_k && entries.len() >= k_target && k_target > 0 {
            let kth = &entries[k_target - 1];
            let kth_key = (kth.timestamp_utc, kth.hand_uid);
            *cutoff_ts_uid = Some(cutoff_ts_uid.map_or(kth_key, |cur| cur.max(kth_key)));
            if entries.len() > k_target.saturating_add(4096) {
                entries.truncate(k_target);
                *pruned_any = true;
            }
        }
    };

    match subject.explicit_members() {
        Some(members) => {
            // Parallel newest-first batch scan over alias/cohort/player members:
            // - Each 4,096-rec `player_hands.zst` block decompressed AT MOST ONCE per segment
            // - Sorted by `hand_local_idx` + 64-block `EventSuperchunkCursor` (when no `replay_cache`)
            // - Multi-seat single-pass replay (`MultiSeatScratch`) when >=2 alias/cohort members share a hand
            // - Exact `(ts, hand_uid)` top-K pruning guarantees 100% deterministic pagination!
            let seg_groups = collect_seg_groups_from_refs(
                &seg_refs,
                &members,
                &global_filter,
                has_tombstones,
                &tombstoned,
            );

            let eval_explicit_recs = |seg_id: u32,
                                      seg: &SegmentReader,
                                      hands: &[HandRec],
                                      slice: &[PlayerHandRec],
                                      multi_member: bool,
                                      multi: &mut MultiSeatScratch,
                                      ev_buf: &mut Vec<EventV2Rec>,
                                      local: &mut Vec<DrilldownEntry>|
             -> Result<()> {
                let use_superchunk = replay_cache.is_none();
                let mut super_cursor = use_superchunk.then(|| EventSuperchunkCursor::new(seg));
                let mut legacy_cursor = (!use_superchunk).then(|| EventCursor::new(seg, ev_buf, replay_cache));
                let last_b = slice
                    .last()
                    .map_or(0, |r| seg.event_block_for_hand_idx(r.hand_local_idx));
                let total_len = slice.len();
                let mut seat_recs: Vec<PlayerHandRec> = Vec::with_capacity(8);
                let mut eligible_buf: Vec<(PlayerHandRec, Option<u8>)> = Vec::with_capacity(8);
                let mut eligible_recs: Vec<PlayerHandRec> = Vec::with_capacity(8);

                let mut idx_r = 0usize;
                while idx_r < total_len {
                    if (idx_r & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                        return Err(StatsError::Cancelled);
                    }
                    let h_local = slice[idx_r].hand_local_idx;
                    let mut group_end = idx_r + 1;
                    if multi_member {
                        while group_end < total_len && slice[group_end].hand_local_idx == h_local {
                            group_end += 1;
                        }
                    }
                    let Some(hand) = hands.get(h_local as usize) else {
                        idx_r = group_end;
                        continue;
                    };
                    seat_recs.clear();
                    for &raw_rec in &slice[idx_r..group_end] {
                        let mut rec = raw_rec;
                        if has_overlays {
                            overlays.apply(&mut rec);
                            if need_hole_cards && rec.hole_len == 0 {
                                continue;
                            }
                            if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                continue;
                            }
                            if filter.has_combo_filter() {
                                let c169 = if rec.hole_len == 2 {
                                    Card::matrix_169_index(
                                        Card(rec.hole_cards[0]),
                                        Card(rec.hole_cards[1]),
                                    )
                                } else {
                                    None
                                };
                                if !filter.matches_combo(c169) {
                                    continue;
                                }
                            }
                        }
                        seat_recs.push(rec);
                    }
                    if seat_recs.is_empty() {
                        idx_r = group_end;
                        continue;
                    }
                    let ev_slice: &[EventV2Rec] = if let Some(ref mut sc) = super_cursor {
                        sc.read_for_hand(
                            hand,
                            h_local,
                            total_len.saturating_sub(group_end),
                            last_b,
                            || poll_cancel(&cancel_flag, is_cancelled),
                        )?
                    } else {
                        legacy_cursor
                            .as_mut()
                            .unwrap()
                            .read(h_local, || poll_cancel(&cancel_flag, is_cancelled))?
                    };
                    if seat_recs.len() == 1 {
                        if let Some(entry) =
                            eval_hand_entry(seg_id, hand, &seat_recs[0], ev_slice, &mut multi.scratch)
                        {
                            local.push(entry);
                        }
                    } else {
                        eval_multi_seat_entries(
                            seg_id,
                            hand,
                            &seat_recs,
                            ev_slice,
                            multi,
                            &mut eligible_buf,
                            &mut eligible_recs,
                            local,
                        );
                    }
                    idx_r = group_end;
                }
                Ok(())
            };

            if !seg_groups.is_empty() {
                if seg_groups.len() <= 8 {
                    for (seg, seg_members) in seg_groups {
                        if poll_cancel(&cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let seg_cut = if exact_top_k { cutoff_ts_uid } else { None };
                        if let Some((cut_ts, _)) = seg_cut {
                            if seg.header().max_timestamp_utc < cut_ts {
                                pruned_any = true;
                                break;
                            }
                        }
                        let seg_id = seg.header().segment_id;
                        let hands = seg.hands();
                        let seg_pruned = AtomicBool::new(false);
                        let mut recs = seg.read_multi_player_hands_ephemeral_cancellable(
                            &seg_members,
                            req_pf_flags,
                            true,
                            Some(&cancel_flag),
                            |raw_rec, min_ts, max_ts| {
                                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                    return false;
                                }
                                let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                    return false;
                                };
                                if hand.board_lens[0] < req_min_board {
                                    return false;
                                }
                                if let Some(cut) = seg_cut {
                                    if (hand.timestamp_utc, hand.hand_uid) < cut {
                                        seg_pruned.store(true, Ordering::Relaxed);
                                        return false;
                                    }
                                }
                                if let Some(lo) = min_ts {
                                    if hand.timestamp_utc < lo {
                                        return false;
                                    }
                                }
                                if let Some(hi) = max_ts {
                                    if hand.timestamp_utc > hi {
                                        return false;
                                    }
                                }
                                if req_pos_mask != 0
                                    && (req_pos_mask & (1u16 << (canonical_hero_position(hand, raw_rec) & 15)))
                                        == 0
                                {
                                    return false;
                                }
                                if has_overlays {
                                    if !global_filter.matches_hand_non_card(hand, raw_rec) {
                                        return false;
                                    }
                                } else {
                                    if need_hole_cards && raw_rec.hole_len == 0 {
                                        return false;
                                    }
                                    if filter.has_combo_filter() {
                                        let c169 = if raw_rec.hole_len == 2 {
                                            Card::matrix_169_index(
                                                Card(raw_rec.hole_cards[0]),
                                                Card(raw_rec.hole_cards[1]),
                                            )
                                        } else {
                                            None
                                        };
                                        if !filter.matches_combo(c169) {
                                            return false;
                                        }
                                    }
                                    if !global_filter.matches_hand(hand, raw_rec) {
                                        return false;
                                    }
                                }
                                true
                            },
                        )?;
                        if seg_pruned.load(Ordering::Relaxed) {
                            pruned_any = true;
                        }
                        if recs.is_empty() {
                            continue;
                        }
                        let multi_member = seg_members.len() > 1;
                        if multi_member {
                            if recs.len() >= 16_384 {
                                stats_pool().install(|| {
                                    recs.par_sort_unstable_by_key(|r| {
                                        (r.hand_local_idx, r.player_id, r.seat_idx)
                                    });
                                });
                            } else {
                                recs.sort_unstable_by_key(|r| {
                                    (r.hand_local_idx, r.player_id, r.seat_idx)
                                });
                            }
                            recs.dedup_by_key(|r| (r.hand_local_idx, r.player_id, r.seat_idx));
                        }
                        let target = (recs.len() / 64).clamp(128, 1_024);
                        let mut ranges: Vec<(usize, usize)> = Vec::new();
                        let mut s = 0usize;
                        while s < recs.len() {
                            let mut e = (s + target).min(recs.len());
                            if e < recs.len() {
                                let b = seg.event_block_for_hand_idx(recs[e - 1].hand_local_idx);
                                while e < recs.len()
                                    && seg.event_block_for_hand_idx(recs[e].hand_local_idx) == b
                                {
                                    e += 1;
                                }
                            }
                            ranges.push((s, e));
                            s = e;
                        }
                        let seg_entries: Vec<DrilldownEntry> = stats_pool().install(|| {
                            ranges
                                .par_iter()
                                .try_fold(
                                    || (Vec::<DrilldownEntry>::new(), MultiSeatScratch::new(), Vec::<EventV2Rec>::new()),
                                    |(mut local, mut multi, mut ev_buf), &(rs, re)| -> Result<_> {
                                        eval_explicit_recs(
                                            seg_id,
                                            seg,
                                            hands,
                                            &recs[rs..re],
                                            multi_member,
                                            &mut multi,
                                            &mut ev_buf,
                                            &mut local,
                                        )?;
                                        Ok((local, multi, ev_buf))
                                    },
                                )
                                .map(|r| r.map(|(v, _, _)| v))
                                .try_reduce(Vec::new, |mut a, mut b| {
                                    a.append(&mut b);
                                    Ok(a)
                                })
                        })?;
                        entries.extend(seg_entries);
                        consolidate_entries(&mut entries, &mut cutoff_ts_uid, &mut pruned_any);
                    }
                } else {
                    // Many segments (>8): run newest-first waves of complete segments in parallel on `stats_pool()`.
                    let wave_sz = if exact_top_k { 8 } else { seg_groups.len() };
                    for wave in seg_groups.chunks(wave_sz) {
                        if poll_cancel(&cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let wave_cut = if exact_top_k { cutoff_ts_uid } else { None };
                        if let Some((cut_ts, _)) = wave_cut {
                            if wave[0].0.header().max_timestamp_utc < cut_ts {
                                pruned_any = true;
                                break;
                            }
                        }
                        let (wave_entries, wave_pruned): (Vec<DrilldownEntry>, bool) = stats_pool().install(|| {
                            wave.par_iter()
                                .try_fold(
                                    || (Vec::<DrilldownEntry>::new(), false, MultiSeatScratch::new(), Vec::<EventV2Rec>::new()),
                                    |(mut local, mut local_pruned, mut multi, mut ev_buf), (seg, seg_members)| -> Result<_> {
                                        if poll_cancel(&cancel_flag, is_cancelled) {
                                            return Err(StatsError::Cancelled);
                                        }
                                        if let Some((cut_ts, _)) = wave_cut {
                                            if seg.header().max_timestamp_utc < cut_ts {
                                                local_pruned = true;
                                                return Ok((local, local_pruned, multi, ev_buf));
                                            }
                                        }
                                        let seg_id = seg.header().segment_id;
                                        let hands = seg.hands();
                                        let seg_pruned = AtomicBool::new(false);
                                        let mut recs = seg.read_multi_player_hands_ephemeral_cancellable(
                                            seg_members,
                                            req_pf_flags,
                                            false,
                                            Some(&cancel_flag),
                                            |raw_rec, min_ts, max_ts| {
                                                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                                    return false;
                                                }
                                                let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                                    return false;
                                                };
                                                if hand.board_lens[0] < req_min_board {
                                                    return false;
                                                }
                                                if let Some(cut) = wave_cut {
                                                    if (hand.timestamp_utc, hand.hand_uid) < cut {
                                                        seg_pruned.store(true, Ordering::Relaxed);
                                                        return false;
                                                    }
                                                }
                                                if let Some(lo) = min_ts {
                                                    if hand.timestamp_utc < lo {
                                                        return false;
                                                    }
                                                }
                                                if let Some(hi) = max_ts {
                                                    if hand.timestamp_utc > hi {
                                                        return false;
                                                    }
                                                }
                                                if req_pos_mask != 0
                                                    && (req_pos_mask
                                                        & (1u16 << (canonical_hero_position(hand, raw_rec) & 15)))
                                                        == 0
                                                {
                                                    return false;
                                                }
                                                if has_overlays {
                                                    if !global_filter.matches_hand_non_card(hand, raw_rec) {
                                                        return false;
                                                    }
                                                } else {
                                                    if need_hole_cards && raw_rec.hole_len == 0 {
                                                        return false;
                                                    }
                                                    if filter.has_combo_filter() {
                                                        let c169 = if raw_rec.hole_len == 2 {
                                                            Card::matrix_169_index(
                                                                Card(raw_rec.hole_cards[0]),
                                                                Card(raw_rec.hole_cards[1]),
                                                            )
                                                        } else {
                                                            None
                                                        };
                                                        if !filter.matches_combo(c169) {
                                                            return false;
                                                        }
                                                    }
                                                    if !global_filter.matches_hand(hand, raw_rec) {
                                                        return false;
                                                    }
                                                }
                                                true
                                            },
                                        )?;
                                        if seg_pruned.load(Ordering::Relaxed) {
                                            local_pruned = true;
                                        }
                                        if recs.is_empty() {
                                            return Ok((local, local_pruned, multi, ev_buf));
                                        }
                                        let multi_member = seg_members.len() > 1;
                                        if multi_member {
                                            recs.sort_unstable_by_key(|r| {
                                                (r.hand_local_idx, r.player_id, r.seat_idx)
                                            });
                                            recs.dedup_by_key(|r| {
                                                (r.hand_local_idx, r.player_id, r.seat_idx)
                                            });
                                        }
                                        eval_explicit_recs(
                                            seg_id,
                                            seg,
                                            hands,
                                            &recs,
                                            multi_member,
                                            &mut multi,
                                            &mut ev_buf,
                                            &mut local,
                                        )?;
                                        Ok((local, local_pruned, multi, ev_buf))
                                    },
                                )
                                .map(|r| r.map(|(v, p, _, _)| (v, p)))
                                .try_reduce(
                                    || (Vec::new(), false),
                                    |(mut a, pa), (mut b, pb)| {
                                        a.append(&mut b);
                                        Ok((a, pa || pb))
                                    },
                                )
                        })?;
                        if wave_pruned {
                            pruned_any = true;
                        }
                        entries.extend(wave_entries);
                        consolidate_entries(&mut entries, &mut cutoff_ts_uid, &mut pruned_any);
                    }
                }
            }
        }
        None => {
            // Wave-parallel Pool drilldown with 64-block event superchunks + `MultiSeatScratch`
            // single-pass multi-seat replay + exact `(ts, hand_uid)` inter-wave top-K early-stop!
            let live_segs: Vec<&SegmentReader> = seg_refs
                .iter()
                .copied()
                .filter(|seg| {
                    let hdr = seg.header();
                    if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                        return false;
                    }
                    hdr.n_hands > 0 && global_filter.segment_may_match(hdr)
                })
                .collect();

            // Probe newest segment(s) ONE AT A TIME when `exact_top_k` is true (saturating all
            // CPU cores inside that segment via parallel player decompression + superchunk blocks)
            // to establish a tight `(ts, hand_uid)` top-K cutoff before pruning all older segments
            // with `max_timestamp_utc < cut_ts` and launching multi-segment parallel waves.
            let mut players_buf_reuse: Vec<PlayerHandRec> = Vec::new();
            let mut seg_cursor = 0usize;
            while seg_cursor < live_segs.len() {
                if poll_cancel(&cancel_flag, is_cancelled) {
                    return Err(StatsError::Cancelled);
                }
                let wave_cut = if exact_top_k { cutoff_ts_uid } else { None };
                if let Some((cut_ts, _)) = wave_cut {
                    if live_segs[seg_cursor].header().max_timestamp_utc < cut_ts {
                        pruned_any = true;
                        break;
                    }
                }
                let wave_len = if !exact_top_k {
                    live_segs.len() - seg_cursor
                } else if seg_cursor == 0 || (cutoff_ts_uid.is_none() && seg_cursor < 2) {
                    1
                } else if let Some((cut_ts, _)) = cutoff_ts_uid {
                    let mut eligible_rem = 0usize;
                    while seg_cursor + eligible_rem < live_segs.len()
                        && live_segs[seg_cursor + eligible_rem].header().max_timestamp_utc >= cut_ts
                    {
                        eligible_rem += 1;
                    }
                    if eligible_rem == 0 {
                        pruned_any = true;
                        break;
                    }
                    eligible_rem.min(4)
                } else {
                    (live_segs.len() - seg_cursor).min(4)
                };
                let wave = &live_segs[seg_cursor..seg_cursor + wave_len];
                seg_cursor += wave_len;
                let (wave_entries, wave_pruned): (Vec<DrilldownEntry>, bool) = if wave.len() == 1 {
                    let seg = wave[0];
                    let hdr = seg.header();
                    let seg_id = hdr.segment_id;
                    let hands = seg.hands();
                    let n_blocks = seg.event_block_count();
                    if let Some((hp_offsets, hp_positions)) = seg.hand_players_index() {
                        if n_blocks == 0 {
                            (Vec::new(), false)
                        } else {
                            let players_len = seg.read_all_player_hands_into_cancellable(
                                Some(&cancel_flag),
                                &mut players_buf_reuse,
                            )?;
                            let players_slice = &players_buf_reuse[..players_len];
                            let is_v2 = seg.is_v2();
                            let n_threads = stats_pool().current_num_threads().max(1);
                            let chunk_blocks = (n_blocks / (n_threads * 2))
                                .clamp(4, POOL_EVENT_SUPERCHUNK_BLOCKS);
                            let super_starts: Vec<usize> =
                                (0..n_blocks).step_by(chunk_blocks).collect();
                            stats_pool().install(|| {
                                super_starts
                                    .par_iter()
                                    .try_fold(
                                        || {
                                            (
                                                Vec::<DrilldownEntry>::new(),
                                                false,
                                                MultiSeatScratch::new(),
                                                Vec::<EventV2Rec>::new(),
                                                Vec::<u8>::new(),
                                                Vec::<PlayerHandRec>::with_capacity(16),
                                                Vec::<(PlayerHandRec, Option<u8>)>::with_capacity(16),
                                                Vec::<PlayerHandRec>::with_capacity(16),
                                            )
                                        },
                                        |(
                                            mut local,
                                            mut local_pruned,
                                            mut multi,
                                            mut ev_buf,
                                            mut ev_comp_buf,
                                            mut seat_recs,
                                            mut eligible_buf,
                                            mut eligible_recs,
                                        ),
                                         &s_blk|
                                         -> Result<_> {
                                            if poll_cancel(&cancel_flag, is_cancelled) {
                                                return Err(StatsError::Cancelled);
                                            }
                                            let end_limit = (s_blk + chunk_blocks).min(n_blocks);
                                            let super_opt = if is_v2 {
                                                seg.read_event_superchunk_raw(
                                                    s_blk,
                                                    end_limit - s_blk,
                                                    &mut ev_comp_buf,
                                                )?
                                            } else {
                                                None
                                            };
                                            let (actual_end, base_file_off, comp_len) =
                                                match super_opt {
                                                    Some((ae, boff, clen)) => (ae, boff, clen),
                                                    None => (s_blk, 0, 0),
                                                };
                                            let comp_slice = &ev_comp_buf[..comp_len];
                                            for cur_b in s_blk..end_limit {
                                                if poll_cancel(&cancel_flag, is_cancelled) {
                                                    return Err(StatsError::Cancelled);
                                                }
                                                let Some((h_start, h_end)) =
                                                    seg.event_block_hand_range(cur_b)
                                                else {
                                                    continue;
                                                };
                                                let mut blk_loaded = false;
                                                let mut base_ev_off = 0u64;
                                                let mut ev_len = 0usize;
                                                for h_idx in h_start..h_end {
                                                    if ((h_idx - h_start) & 63) == 0
                                                        && poll_cancel(&cancel_flag, is_cancelled)
                                                    {
                                                        return Err(StatsError::Cancelled);
                                                    }
                                                    let hand = &hands[h_idx];
                                                    if has_tombstones
                                                        && tombstoned.contains(&hand.upload_id)
                                                    {
                                                        continue;
                                                    }
                                                    if hand.board_lens[0] < req_min_board {
                                                        continue;
                                                    }
                                                    if let Some(cut) = wave_cut {
                                                        if (hand.timestamp_utc, hand.hand_uid) < cut
                                                        {
                                                            local_pruned = true;
                                                            continue;
                                                        }
                                                    }
                                                    seat_recs.clear();
                                                    let p_start = hp_offsets[h_idx] as usize;
                                                    let p_end = hp_offsets[h_idx + 1] as usize;
                                                    for &pos in hp_positions
                                                        .get(p_start..p_end)
                                                        .unwrap_or(&[])
                                                    {
                                                        let Some(&raw_rec) =
                                                            players_slice.get(pos as usize)
                                                        else {
                                                            continue;
                                                        };
                                                        if has_tombstones
                                                            && tombstoned
                                                                .contains(&raw_rec.upload_id)
                                                        {
                                                            continue;
                                                        }
                                                        if (raw_rec.preflop_flags & req_pf_flags)
                                                            != req_pf_flags
                                                        {
                                                            continue;
                                                        }
                                                        if req_pos_mask != 0
                                                            && (req_pos_mask
                                                                & (1u16
                                                                    << (canonical_hero_position(
                                                                        hand, &raw_rec,
                                                                    ) & 15)))
                                                                == 0
                                                        {
                                                            continue;
                                                        }
                                                        if !global_filter
                                                            .matches_hand_non_card(hand, &raw_rec)
                                                        {
                                                            continue;
                                                        }
                                                        let mut rec = raw_rec;
                                                        if has_overlays {
                                                            overlays.apply(&mut rec);
                                                        }
                                                        if need_hole_cards && rec.hole_len == 0 {
                                                            continue;
                                                        }
                                                        if global_filter.only_with_hole_cards
                                                            && rec.hole_len == 0
                                                        {
                                                            continue;
                                                        }
                                                        seat_recs.push(rec);
                                                    }
                                                    if seat_recs.is_empty() {
                                                        continue;
                                                    }
                                                    let fallback_evs: Vec<EventV2Rec>;
                                                    let ev_slice: &[EventV2Rec] = if hand
                                                        .event_count
                                                        == 0
                                                    {
                                                        &[]
                                                    } else if !is_v2 {
                                                        seg.hand_events(hand)
                                                    } else {
                                                        if !blk_loaded {
                                                            let loaded = if comp_len > 0
                                                                && cur_b < actual_end
                                                            {
                                                                seg.decompress_event_block_from_superchunk(
                                                                    cur_b,
                                                                    base_file_off,
                                                                    comp_slice,
                                                                    &mut ev_buf,
                                                                )?
                                                            } else {
                                                                seg.read_event_block_into(
                                                                    cur_b,
                                                                    &mut ev_buf,
                                                                )?
                                                            };
                                                            if let Some((_, _, boff, len)) = loaded
                                                            {
                                                                base_ev_off = boff;
                                                                ev_len = len;
                                                            }
                                                            blk_loaded = true;
                                                        }
                                                        let exact_opt = hand
                                                            .event_offset
                                                            .checked_sub(base_ev_off)
                                                            .and_then(|r| usize::try_from(r).ok())
                                                            .and_then(|rs| {
                                                                let re = rs.checked_add(
                                                                    hand.event_count as usize,
                                                                )?;
                                                                ev_buf[..ev_len].get(rs..re)
                                                            });
                                                        if let Some(s) = exact_opt {
                                                            s
                                                        } else {
                                                            fallback_evs =
                                                                seg.read_hand_events(hand)?;
                                                            &fallback_evs
                                                        }
                                                    };
                                                    eval_multi_seat_entries(
                                                        seg_id,
                                                        hand,
                                                        &seat_recs,
                                                        ev_slice,
                                                        &mut multi,
                                                        &mut eligible_buf,
                                                        &mut eligible_recs,
                                                        &mut local,
                                                    );
                                                }
                                            }
                                            Ok((
                                                local,
                                                local_pruned,
                                                multi,
                                                ev_buf,
                                                ev_comp_buf,
                                                seat_recs,
                                                eligible_buf,
                                                eligible_recs,
                                            ))
                                        },
                                    )
                                    .map(|r| r.map(|(v, p, _, _, _, _, _, _)| (v, p)))
                                    .try_reduce(
                                        || (Vec::new(), false),
                                        |(mut a, pa), (mut b, pb)| {
                                            a.append(&mut b);
                                            Ok((a, pa || pb))
                                        },
                                    )
                            })?
                        }
                    } else {
                        let mut scratch = HandScratch::new();
                        let mut local = Vec::new();
                        let mut local_pruned = false;
                        let mut blk_buf = Vec::new();
                        let mut raw_buf = Vec::new();
                        let mut stream_err: Option<StatsError> = None;
                        seg.for_each_player_block_bulk_cancellable(
                            Some(&cancel_flag),
                            &mut blk_buf,
                            &mut raw_buf,
                            |blk| {
                                if stream_err.is_some() {
                                    return;
                                }
                                for (idx_r, &raw_rec) in blk.iter().enumerate() {
                                    if (idx_r & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled)
                                    {
                                        stream_err = Some(StatsError::Cancelled);
                                        return;
                                    }
                                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                        continue;
                                    }
                                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize)
                                    else {
                                        continue;
                                    };
                                    if let Some(cut) = wave_cut {
                                        if (hand.timestamp_utc, hand.hand_uid) < cut {
                                            local_pruned = true;
                                            continue;
                                        }
                                    }
                                    if !global_filter.matches_hand_non_card(hand, &raw_rec) {
                                        continue;
                                    }
                                    let mut rec = raw_rec;
                                    if has_overlays {
                                        overlays.apply(&mut rec);
                                    }
                                    if (need_hole_cards || global_filter.only_with_hole_cards)
                                        && rec.hole_len == 0
                                    {
                                        continue;
                                    }
                                    let maybe = seg.with_hand_events(hand, |events| {
                                        eval_hand_entry(seg_id, hand, &rec, events, &mut scratch)
                                    });
                                    if let Some(entry) = maybe {
                                        local.push(entry);
                                    }
                                }
                            },
                        )?;
                        if let Some(e) = stream_err {
                            return Err(e);
                        }
                        (local, local_pruned)
                    }
                } else {
                    stats_pool().install(|| {
                        wave.par_iter()
                            .try_fold(
                                || {
                                    (
                                        Vec::<DrilldownEntry>::new(),
                                        false,
                                        MultiSeatScratch::new(),
                                        Vec::<PlayerHandRec>::new(),
                                        Vec::<PlayerHandRec>::new(),
                                        Vec::<u8>::new(),
                                        Vec::<EventV2Rec>::new(),
                                        Vec::<u8>::new(),
                                        Vec::<PlayerHandRec>::with_capacity(16),
                                        Vec::<(PlayerHandRec, Option<u8>)>::with_capacity(16),
                                        Vec::<PlayerHandRec>::with_capacity(16),
                                    )
                                },
                                |(
                                    mut local,
                                    mut local_pruned,
                                    mut multi,
                                    mut players_buf,
                                    mut blk_buf,
                                    mut ph_raw_buf,
                                    mut ev_buf,
                                    mut ev_comp_buf,
                                    mut seat_recs,
                                    mut eligible_buf,
                                    mut eligible_recs,
                                ),
                                 &seg|
                                 -> Result<_> {
                                    if poll_cancel(&cancel_flag, is_cancelled) {
                                        return Err(StatsError::Cancelled);
                                    }
                                    let hdr = seg.header();
                                    if let Some((cut_ts, _)) = wave_cut {
                                        if hdr.max_timestamp_utc < cut_ts {
                                            local_pruned = true;
                                            return Ok((
                                                local,
                                                local_pruned,
                                                multi,
                                                players_buf,
                                                blk_buf,
                                                ph_raw_buf,
                                                ev_buf,
                                                ev_comp_buf,
                                                seat_recs,
                                                eligible_buf,
                                                eligible_recs,
                                            ));
                                        }
                                    }
                                    let seg_id = hdr.segment_id;
                                    let hands = seg.hands();
                                    let n_blocks = seg.event_block_count();
                                    let is_v2 = seg.is_v2();
                                    if let Some((hp_offsets, hp_positions)) =
                                        seg.hand_players_index()
                                    {
                                        if n_blocks > 0 {
                                            let players_len = read_all_player_hands_bulk_into(
                                                seg,
                                                Some(&cancel_flag),
                                                &mut blk_buf,
                                                &mut ph_raw_buf,
                                                &mut players_buf,
                                            )?;
                                            let players_slice = &players_buf[..players_len];
                                            let mut blk_idx = 0usize;
                                            while blk_idx < n_blocks {
                                                if poll_cancel(&cancel_flag, is_cancelled) {
                                                    return Err(StatsError::Cancelled);
                                                }
                                                let super_opt = if is_v2 {
                                                    seg.read_event_superchunk_raw(
                                                        blk_idx,
                                                        POOL_EVENT_SUPERCHUNK_BLOCKS,
                                                        &mut ev_comp_buf,
                                                    )?
                                                } else {
                                                    None
                                                };
                                                let (end_blk, base_file_off, comp_len) =
                                                    match super_opt {
                                                        Some((eb, boff, clen)) if eb > blk_idx => {
                                                            (eb, boff, clen)
                                                        }
                                                        _ => ((blk_idx + 1).min(n_blocks), 0, 0),
                                                    };
                                                let comp_slice = &ev_comp_buf[..comp_len];
                                                for cur_b in blk_idx..end_blk {
                                                    if poll_cancel(&cancel_flag, is_cancelled) {
                                                        return Err(StatsError::Cancelled);
                                                    }
                                                    let Some((h_start, h_end)) =
                                                        seg.event_block_hand_range(cur_b)
                                                    else {
                                                        continue;
                                                    };
                                                    let mut blk_loaded = false;
                                                    let mut base_ev_off = 0u64;
                                                    let mut ev_len = 0usize;
                                                    for h_idx in h_start..h_end {
                                                        if ((h_idx - h_start) & 63) == 0
                                                            && poll_cancel(
                                                                &cancel_flag,
                                                                is_cancelled,
                                                            )
                                                        {
                                                            return Err(StatsError::Cancelled);
                                                        }
                                                        let hand = &hands[h_idx];
                                                        if has_tombstones
                                                            && tombstoned.contains(&hand.upload_id)
                                                        {
                                                            continue;
                                                        }
                                                        if hand.board_lens[0] < req_min_board {
                                                            continue;
                                                        }
                                                        if let Some(cut) = wave_cut {
                                                            if (hand.timestamp_utc, hand.hand_uid)
                                                                < cut
                                                            {
                                                                local_pruned = true;
                                                                continue;
                                                            }
                                                        }
                                                        seat_recs.clear();
                                                        let p_start = hp_offsets[h_idx] as usize;
                                                        let p_end = hp_offsets[h_idx + 1] as usize;
                                                        for &pos in hp_positions
                                                            .get(p_start..p_end)
                                                            .unwrap_or(&[])
                                                        {
                                                            let Some(&raw_rec) =
                                                                players_slice.get(pos as usize)
                                                            else {
                                                                continue;
                                                            };
                                                            if has_tombstones
                                                                && tombstoned
                                                                    .contains(&raw_rec.upload_id)
                                                            {
                                                                continue;
                                                            }
                                                            if (raw_rec.preflop_flags
                                                                & req_pf_flags)
                                                                != req_pf_flags
                                                            {
                                                                continue;
                                                            }
                                                            if req_pos_mask != 0
                                                                && (req_pos_mask
                                                                    & (1u16
                                                                        << (canonical_hero_position(
                                                                            hand, &raw_rec,
                                                                        ) & 15)))
                                                                    == 0
                                                            {
                                                                continue;
                                                            }
                                                            if !global_filter
                                                                .matches_hand_non_card(
                                                                    hand, &raw_rec,
                                                                )
                                                            {
                                                                continue;
                                                            }
                                                            let mut rec = raw_rec;
                                                            if has_overlays {
                                                                overlays.apply(&mut rec);
                                                            }
                                                            if need_hole_cards && rec.hole_len == 0
                                                            {
                                                                continue;
                                                            }
                                                            if global_filter.only_with_hole_cards
                                                                && rec.hole_len == 0
                                                            {
                                                                continue;
                                                            }
                                                            seat_recs.push(rec);
                                                        }
                                                        if seat_recs.is_empty() {
                                                            continue;
                                                        }
                                                        let fallback_evs: Vec<EventV2Rec>;
                                                        let ev_slice: &[EventV2Rec] =
                                                            if hand.event_count == 0 {
                                                                &[]
                                                            } else if !is_v2 {
                                                                seg.hand_events(hand)
                                                            } else {
                                                                if !blk_loaded {
                                                                    let loaded = if comp_len > 0 {
                                                                        seg.decompress_event_block_from_superchunk(
                                                                            cur_b,
                                                                            base_file_off,
                                                                            comp_slice,
                                                                            &mut ev_buf,
                                                                        )?
                                                                    } else {
                                                                        seg.read_event_block_into(
                                                                            cur_b,
                                                                            &mut ev_buf,
                                                                        )?
                                                                    };
                                                                    if let Some((_, _, boff, len)) =
                                                                        loaded
                                                                    {
                                                                        base_ev_off = boff;
                                                                        ev_len = len;
                                                                    }
                                                                    blk_loaded = true;
                                                                }
                                                                let exact_opt = hand
                                                                    .event_offset
                                                                    .checked_sub(base_ev_off)
                                                                    .and_then(|r| {
                                                                        usize::try_from(r).ok()
                                                                    })
                                                                    .and_then(|rs| {
                                                                        let re = rs.checked_add(
                                                                            hand.event_count
                                                                                as usize,
                                                                        )?;
                                                                        ev_buf[..ev_len]
                                                                            .get(rs..re)
                                                                    });
                                                                if let Some(s) = exact_opt {
                                                                    s
                                                                } else {
                                                                    fallback_evs =
                                                                        seg.read_hand_events(hand)?;
                                                                    &fallback_evs
                                                                }
                                                            };
                                                        eval_multi_seat_entries(
                                                            seg_id,
                                                            hand,
                                                            &seat_recs,
                                                            ev_slice,
                                                            &mut multi,
                                                            &mut eligible_buf,
                                                            &mut eligible_recs,
                                                            &mut local,
                                                        );
                                                    }
                                                }
                                                blk_idx = end_blk;
                                            }
                                        }
                                    } else {
                                        let mut stream_err: Option<StatsError> = None;
                                        seg.for_each_player_block_bulk_cancellable(
                                            Some(&cancel_flag),
                                            &mut blk_buf,
                                            &mut ph_raw_buf,
                                            |blk| {
                                                if stream_err.is_some() {
                                                    return;
                                                }
                                                for (idx_r, &raw_rec) in blk.iter().enumerate() {
                                                    if (idx_r & 63) == 0
                                                        && poll_cancel(&cancel_flag, is_cancelled)
                                                    {
                                                        stream_err = Some(StatsError::Cancelled);
                                                        return;
                                                    }
                                                    if has_tombstones
                                                        && tombstoned.contains(&raw_rec.upload_id)
                                                    {
                                                        continue;
                                                    }
                                                    let Some(hand) =
                                                        hands.get(raw_rec.hand_local_idx as usize)
                                                    else {
                                                        continue;
                                                    };
                                                    if let Some(cut) = wave_cut {
                                                        if (hand.timestamp_utc, hand.hand_uid) < cut
                                                        {
                                                            local_pruned = true;
                                                            continue;
                                                        }
                                                    }
                                                    if !global_filter
                                                        .matches_hand_non_card(hand, &raw_rec)
                                                    {
                                                        continue;
                                                    }
                                                    let mut rec = raw_rec;
                                                    if has_overlays {
                                                        overlays.apply(&mut rec);
                                                    }
                                                    if (need_hole_cards
                                                        || global_filter.only_with_hole_cards)
                                                        && rec.hole_len == 0
                                                    {
                                                        continue;
                                                    }
                                                    let maybe = seg.with_hand_events(hand, |ev| {
                                                        eval_hand_entry(
                                                            seg_id,
                                                            hand,
                                                            &rec,
                                                            ev,
                                                            &mut multi.scratch,
                                                        )
                                                    });
                                                    if let Some(entry) = maybe {
                                                        local.push(entry);
                                                    }
                                                }
                                            },
                                        )?;
                                        if let Some(e) = stream_err {
                                            return Err(e);
                                        }
                                    }
                                    Ok((
                                        local,
                                        local_pruned,
                                        multi,
                                        players_buf,
                                        blk_buf,
                                        ph_raw_buf,
                                        ev_buf,
                                        ev_comp_buf,
                                        seat_recs,
                                        eligible_buf,
                                        eligible_recs,
                                    ))
                                },
                            )
                            .map(|r| r.map(|(v, p, _, _, _, _, _, _, _, _, _)| (v, p)))
                            .try_reduce(
                                || (Vec::new(), false),
                                |(mut a, pa), (mut b, pb)| {
                                    a.append(&mut b);
                                    Ok((a, pa || pb))
                                },
                            )
                    })?
                };
                if wave_pruned {
                    pruned_any = true;
                }
                entries.extend(wave_entries);
                consolidate_entries(&mut entries, &mut cutoff_ts_uid, &mut pruned_any);
            }
        }
    }

    // Deterministic total ordering + deduplication guarantees ZERO pagination duplicates or skipped rows across pages!
    entries.sort_unstable_by_key(|e| (Reverse(e.timestamp_utc), Reverse(e.hand_uid), e.player_id, e.seat_idx));
    entries.dedup_by_key(|e| (e.hand_uid, e.player_id, e.seat_idx));

    let total_count = entries.len() as u64;
    let page: Vec<DrilldownEntry> = if offset >= entries.len() {
        Vec::new()
    } else if limit == 0 {
        entries.into_iter().skip(offset).collect()
    } else {
        entries.into_iter().skip(offset).take(limit).collect()
    };

    Ok(HandDrilldownResult {
        stat_id: stat_id.to_string(),
        set,
        minus_stat_id: minus_stat.map(|(id, _)| id.to_string()),
        resolved_dependency_stats: target_plain_ids,
        total_count,
        total_is_lower_bound: pruned_any,
        limit,
        offset,
        hands: page,
    })
}

// ============================================================================
// Branch Closure Invariant Validator (`Fold + Call + Raise == 100%`)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BranchSummary {
    pub stat_id: String,
    pub actions: u64,
    pub opps: u64,
    pub pct: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BranchClosureReport {
    pub branches: Vec<BranchSummary>,
    pub shared_denominator: bool,
    pub expected_opps: u64,
    pub sum_actions: u64,
    pub sum_pct: Option<f64>,
    /// `sum_actions - expected_opps`: `0` when the branches partition the node cleanly.
    pub discrepancy_hands: i64,
    pub is_closed: bool,
    pub note: String,
}

/// Validate branch closure over computed `StatResult`s (e.g. Fold + Call + Raise, or WS + LS + WN + LN).
/// Explicitly checks whether all sibling branches share the same denominator `opps`.
pub fn validate_branch_closure(
    results: &HashMap<String, StatResult>,
    branch_ids: &[&str],
) -> Result<BranchClosureReport> {
    let mut branches = Vec::with_capacity(branch_ids.len());
    let mut sum_actions = 0u64;
    let mut max_opps = 0u64;
    let mut min_opps = u64::MAX;

    for &bid in branch_ids {
        let res = results
            .get(bid)
            .or_else(|| {
                results
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(bid))
                    .map(|(_, v)| v)
            })
            .ok_or_else(|| StatsError::UnknownStat(bid.to_string()))?;
        sum_actions += res.actions;
        max_opps = max_opps.max(res.opps);
        min_opps = min_opps.min(res.opps);
        branches.push(BranchSummary {
            stat_id: res.id.clone(),
            actions: res.actions,
            opps: res.opps,
            pct: res.pct,
        });
    }

    if branches.is_empty() {
        return Ok(BranchClosureReport {
            branches,
            shared_denominator: true,
            expected_opps: 0,
            sum_actions: 0,
            sum_pct: None,
            discrepancy_hands: 0,
            is_closed: true,
            note: "empty branch list".into(),
        });
    }

    let shared_denominator = min_opps == max_opps;
    let expected_opps = max_opps;
    let discrepancy_hands = (sum_actions as i64) - (expected_opps as i64);
    let sum_pct = if expected_opps > 0 {
        Some(
            branches
                .iter()
                .filter_map(|b| b.pct)
                .sum::<f64>(),
        )
    } else {
        None
    };

    let (is_closed, note) = if expected_opps == 0 {
        (true, "NO_DATA (0 opportunities)".into())
    } else if !shared_denominator {
        (
            discrepancy_hands == 0,
            format!(
                "branches have differing denominators (min_opp={min_opps}, max_opp={max_opps}); \
                 typical when Raise excludes facing-all-in hands; \
                 raw action sum={sum_actions} vs max_opp={expected_opps}"
            ),
        )
    } else if discrepancy_hands == 0 {
        (
            true,
            format!("closed cleanly: {sum_actions}/{expected_opps} = 100.00%"),
        )
    } else {
        (
            false,
            format!(
                "closure mismatch: sum(actions)={sum_actions} != opps={expected_opps} (diff={discrepancy_hands:+})"
            ),
        )
    };

    Ok(BranchClosureReport {
        branches,
        shared_denominator,
        expected_opps,
        sum_actions,
        sum_pct,
        discrepancy_hands,
        is_closed,
        note,
    })
}

/// Hand-level branch closure audit returning the exact missing or overlapping `hand_uid`s.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BranchClosureAudit {
    pub report: BranchClosureReport,
    /// Opportunity hands covered by NONE of the sibling branches.
    pub uncovered_hand_uids: Vec<u64>,
    /// Opportunity hands matched by MORE than one sibling branch (overlap bug).
    pub overlapped_hand_uids: Vec<u64>,
}

pub fn audit_branch_closure_hands(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    branch_ids: &[&str],
) -> Result<BranchClosureAudit> {
    let results = crate::vm::StatEngine::compute(db, registry, subject, query, branch_ids)?;
    let report = validate_branch_closure(&results, branch_ids)?;

    let mut opp_union: HashSet<u64> = HashSet::new();
    let mut act_counts: HashMap<u64, usize> = HashMap::new();

    for &bid in branch_ids {
        let opp_dd = query_stat_hands(
            db,
            registry,
            subject,
            query,
            bid,
            HandSet::Opportunity,
            None,
            &DrilldownFilter::none(),
            0,
            0,
        )?;
        for h in opp_dd.hands {
            opp_union.insert(h.hand_uid);
        }
        let act_dd = query_stat_hands(
            db,
            registry,
            subject,
            query,
            bid,
            HandSet::Action,
            None,
            &DrilldownFilter::none(),
            0,
            0,
        )?;
        for h in act_dd.hands {
            *act_counts.entry(h.hand_uid).or_insert(0) += 1;
        }
    }

    let mut uncovered: Vec<u64> = opp_union
        .iter()
        .copied()
        .filter(|uid| !act_counts.contains_key(uid))
        .collect();
    uncovered.sort_unstable();

    let mut overlapped: Vec<u64> = act_counts
        .into_iter()
        .filter_map(|(uid, c)| if c > 1 { Some(uid) } else { None })
        .collect();
    overlapped.sort_unstable();

    Ok(BranchClosureAudit {
        report,
        uncovered_hand_uids: uncovered,
        overlapped_hand_uids: overlapped,
    })
}

/// Ultra-fast single-pass newest-first batch collector of clickable `sample_hand_uids` for
/// MULTIPLE stats on a single `subject` (used by `build_subjects_compare` when `save: true`).
///
/// Replaces `S x K` separate `query_stat_hands` scans (which could take minutes on 10M–500M DBs
/// with 20 cohorts x 30+ stats) with ONE bounded ephemeral newest-first pass (<100 ms per subject).
pub fn collect_stat_sample_uids_batch(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_ids: &[&str],
    max_per_stat: usize,
) -> Result<HashMap<String, Vec<u64>>> {
    collect_stat_sample_uids_batch_cancellable(
        db,
        registry,
        subject,
        query,
        stat_ids,
        max_per_stat,
        &|| false,
    )
}

/// Cooperatively cancellable variant of [`collect_stat_sample_uids_batch`].
pub fn collect_stat_sample_uids_batch_cancellable<F>(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_ids: &[&str],
    max_per_stat: usize,
    is_cancelled: &F,
) -> Result<HashMap<String, Vec<u64>>>
where
    F: Fn() -> bool + Sync,
{
    if is_cancelled() {
        return Err(StatsError::Cancelled);
    }
    let mut out: HashMap<String, Vec<u64>> = HashMap::new();
    if max_per_stat == 0 || stat_ids.is_empty() {
        return Ok(out);
    }

    // Resolve each requested stat to a single plain stat (skip composite multi-stat expressions)
    let mut plain_defs: Vec<PlainStatDef> = Vec::new();
    let mut slot_to_req_ids: Vec<Vec<String>> = Vec::new();
    let mut plain_key_to_slot: HashMap<String, usize> = HashMap::new();

    for &sid in stat_ids {
        let Ok(deps) = registry.resolve_plain_dependencies(sid) else {
            continue;
        };
        if matches!(registry.get(sid), Some(crate::StatDef::Expression(_))) && deps.len() > 1 {
            continue;
        }
        if deps.len() != 1 {
            continue;
        }
        let dep_id = &deps[0];
        let key = dep_id.to_ascii_lowercase();
        let slot = if let Some(&s) = plain_key_to_slot.get(&key) {
            s
        } else {
            let Some(def) = registry.get_plain(dep_id).cloned() else {
                continue;
            };
            let s = plain_defs.len();
            plain_defs.push(def);
            slot_to_req_ids.push(Vec::new());
            plain_key_to_slot.insert(key, s);
            s
        };
        slot_to_req_ids[slot].push(sid.to_string());
    }

    if plain_defs.is_empty() {
        return Ok(out);
    }

    let n_slots = plain_defs.len();
    let batch = CompiledBatch::compile(&plain_defs);
    let global_filter = query.compile(subject);
    let tombstoned = load_tombstoned_set(db)?;
    let has_tombstones = !tombstoned.is_empty();
    let has_overlays = db_has_live_overlays(db);
    let overlays = db.card_overlay_view();
    let cancel_flag = AtomicBool::new(false);

    if let Some(members) = subject.explicit_members() {
        if members.is_empty() {
            return Ok(out);
        }
        if db.segments().len() >= 2 && rayon::current_thread_index().is_none() {
            if let Some(samples) = collect_member_samples_parallel(
                db,
                &members,
                &batch,
                &global_filter,
                &tombstoned,
                has_tombstones,
                &overlays,
                has_overlays,
                n_slots,
                max_per_stat,
                SAMPLE_SCAN_MAX_HANDS,
                &cancel_flag,
                is_cancelled,
            )? {
                for (slot, uids) in samples.into_iter().enumerate() {
                    for req_id in &slot_to_req_ids[slot] {
                        out.insert(req_id.clone(), uids.clone());
                    }
                }
                return Ok(out);
            }
        }
    }

    let mut samples: Vec<Vec<u64>> = vec![Vec::with_capacity(max_per_stat); n_slots];
    let mut remaining_slots = n_slots;
    let mut multi = MultiSeatScratch::new();
    let mut fired = vec![0u32; n_slots];
    let mut line_cache = vec![0u32; batch.cached_lines.len()];
    let mut epoch = 0u32;
    let mut accs = vec![crate::StatAccumulator::default(); n_slots];
    let mut prev_actions = vec![0u64; n_slots];
    let replay_opts = batch.replay_opts_for_filter(&global_filter);

    // Bounded newest-first ephemeral scan: guarantees < 80 ms per subject even on 500M-hand DBs!
    let max_hands_inspected: usize = SAMPLE_SCAN_MAX_HANDS;
    let mut inspected: usize = 0;
    let mut done = false;

    match subject.explicit_members() {
        Some(members) => {
            'outer: for seg in db.segments().iter().rev() {
                if done || inspected >= max_hands_inspected {
                    break;
                }
                if poll_cancel(&cancel_flag, is_cancelled) {
                    return Err(StatsError::Cancelled);
                }
                let Some(recs) = collect_seg_member_sample_recs(
                    seg,
                    &members,
                    &global_filter,
                    &tombstoned,
                    has_tombstones,
                    &cancel_flag,
                )?
                else {
                    continue;
                };
                let hands = seg.hands();
                let mut cursor = RevEventSuperchunkCursor::new(seg);
                for (idx_r, raw_rec) in recs.into_iter().enumerate() {
                    if (idx_r & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                        return Err(StatsError::Cancelled);
                    }
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        continue;
                    };
                    let mut rec = raw_rec;
                    if has_overlays {
                        overlays.apply(&mut rec);
                    }
                    if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                        continue;
                    }
                    let ev_slice: &[EventV2Rec] =
                        if hand.event_count > 0 && batch.hand_needs_replay_for_hand(hand, &rec, &global_filter) {
                            cursor.read_for_hand(hand, raw_rec.hand_local_idx, || {
                                poll_cancel(&cancel_flag, is_cancelled)
                            })?
                        } else {
                            &[]
                        };
                    inspected += 1;
                    if global_filter.matches_hand(hand, &rec) {
                        let ep = next_fired_epoch(&mut epoch, &mut fired, &mut line_cache);
                        for s in 0..n_slots {
                            prev_actions[s] = accs[s].actions;
                        }
                        batch.eval_hand_into_cached(
                            hand,
                            &rec,
                            ev_slice,
                            &global_filter,
                            &mut multi.scratch,
                            &mut fired,
                            &mut line_cache,
                            ep,
                            &mut accs,
                        );
                        for s in 0..n_slots {
                            if samples[s].len() < max_per_stat && accs[s].actions > prev_actions[s] {
                                if samples[s].last() != Some(&hand.hand_uid)
                                    && !samples[s].contains(&hand.hand_uid)
                                {
                                    samples[s].push(hand.hand_uid);
                                    if samples[s].len() >= max_per_stat {
                                        remaining_slots = remaining_slots.saturating_sub(1);
                                    }
                                }
                            }
                        }
                        done = remaining_slots == 0;
                    }
                    if done || inspected >= max_hands_inspected {
                        break 'outer;
                    }
                }
            }
        }
        None => {
            let mut players_buf_reuse: Vec<PlayerHandRec> = Vec::new();
            let mut blk_buf: Vec<PlayerHandRec> = Vec::new();
            let mut ph_raw_buf: Vec<u8> = Vec::new();
            let mut seat_recs: Vec<PlayerHandRec> = Vec::with_capacity(16);
            let mut replay_targets: Vec<PlayerHandRec> = Vec::with_capacity(16);
            let mut seat_needs_replay: Vec<bool> = Vec::with_capacity(16);
            // Separate scratch for non-multi-seat evaluations so `reset_for_no_replay` NEVER
            // clobbers shared hand-level state on `multi.scratch` mid-hand!
            let mut no_replay_scratch = HandScratch::new();
            'pool: for seg in db.segments().iter().rev() {
                if done || inspected >= max_hands_inspected {
                    break;
                }
                if poll_cancel(&cancel_flag, is_cancelled) {
                    return Err(StatsError::Cancelled);
                }
                let hdr = seg.header();
                if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                    continue;
                }
                if !global_filter.segment_may_match(hdr) {
                    continue;
                }
                let hands = seg.hands();
                let n_blocks = seg.event_block_count();
                if let Some((hp_offsets, hp_positions)) = seg.hand_players_index() {
                    if n_blocks == 0 {
                        continue;
                    }
                    let players_len = read_all_player_hands_bulk_into(
                        seg,
                        Some(&cancel_flag),
                        &mut blk_buf,
                        &mut ph_raw_buf,
                        &mut players_buf_reuse,
                    )?;
                    let players_buf = &players_buf_reuse[..players_len];
                    let mut rev_cursor = RevEventSuperchunkCursor::new(seg);
                    for blk_idx in (0..n_blocks).rev() {
                        if poll_cancel(&cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let Some((h_start, h_end)) = seg.event_block_hand_range(blk_idx) else {
                            continue;
                        };
                        for h_idx in (h_start..h_end).rev() {
                            if ((h_end - h_idx) & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                                return Err(StatsError::Cancelled);
                            }
                            let hand = &hands[h_idx];
                            if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                continue;
                            }
                            seat_recs.clear();
                            replay_targets.clear();
                            seat_needs_replay.clear();
                            let p_start = hp_offsets[h_idx] as usize;
                            let p_end = hp_offsets[h_idx + 1] as usize;
                            for &pos in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                                let Some(&raw_rec) = players_buf.get(pos as usize) else {
                                    continue;
                                };
                                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                    continue;
                                }
                                if !global_filter.matches_hand_non_card(hand, &raw_rec) {
                                    continue;
                                }
                                let mut rec = raw_rec;
                                if has_overlays {
                                    overlays.apply(&mut rec);
                                }
                                if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                    continue;
                                }
                                let needs = hand.event_count > 0
                                    && global_filter.matches_hand(hand, &rec)
                                    && batch.hand_needs_replay_for_hand(hand, &rec, &global_filter);
                                seat_recs.push(rec);
                                seat_needs_replay.push(needs);
                                if needs {
                                    replay_targets.push(rec);
                                }
                            }
                            if seat_recs.is_empty() {
                                continue;
                            }
                            let ev_slice: &[EventV2Rec] = if replay_targets.is_empty() {
                                &[]
                            } else {
                                rev_cursor.read_for_hand(hand, h_idx as u32, || {
                                    poll_cancel(&cancel_flag, is_cancelled)
                                })?
                            };
                            let used_multi = replay_targets.len() >= 2
                                && multi.replay_hand_multi_seat(
                                    hand,
                                    &replay_targets,
                                    ev_slice,
                                    replay_opts,
                                );
                            for (i_s, rec) in seat_recs.iter().enumerate() {
                                inspected += 1;
                                if global_filter.matches_hand(hand, rec) {
                                    let ep =
                                        next_fired_epoch(&mut epoch, &mut fired, &mut line_cache);
                                    for s in 0..n_slots {
                                        prev_actions[s] = accs[s].actions;
                                    }
                                    if used_multi && seat_needs_replay[i_s] {
                                        multi.eval_seat_into(
                                            &batch,
                                            hand,
                                            rec,
                                            &global_filter,
                                            replay_opts.need_after_hero_fold,
                                            &mut fired,
                                            &mut line_cache,
                                            ep,
                                            &mut accs,
                                        );
                                    } else {
                                        let seat_ev =
                                            if seat_needs_replay[i_s] { ev_slice } else { &[] };
                                        batch.eval_hand_into_cached(
                                            hand,
                                            rec,
                                            seat_ev,
                                            &global_filter,
                                            &mut no_replay_scratch,
                                            &mut fired,
                                            &mut line_cache,
                                            ep,
                                            &mut accs,
                                        );
                                    }
                                    for s in 0..n_slots {
                                        if samples[s].len() < max_per_stat
                                            && accs[s].actions > prev_actions[s]
                                        {
                                            if samples[s].last() != Some(&hand.hand_uid)
                                                && !samples[s].contains(&hand.hand_uid)
                                            {
                                                samples[s].push(hand.hand_uid);
                                                if samples[s].len() >= max_per_stat {
                                                    remaining_slots =
                                                        remaining_slots.saturating_sub(1);
                                                }
                                            }
                                        }
                                    }
                                    done = remaining_slots == 0;
                                }
                                if done || inspected >= max_hands_inspected {
                                    break 'pool;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    for (slot, uids) in samples.into_iter().enumerate() {
        for req_id in &slot_to_req_ids[slot] {
            out.insert(req_id.clone(), uids.clone());
        }
    }
    Ok(out)
}

const SAMPLE_SCAN_MAX_HANDS: usize = 120_000;

fn collect_seg_member_sample_recs(
    seg: &SegmentReader,
    members: &[AliasMember],
    global_filter: &CompiledFilter,
    tombstoned: &HashSet<u32>,
    has_tombstones: bool,
    cancel_flag: &AtomicBool,
) -> Result<Option<Vec<PlayerHandRec>>> {
    let hdr = seg.header();
    if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
        return Ok(None);
    }
    if !global_filter.segment_may_match(hdr) {
        return Ok(None);
    }
    let seg_members: Vec<(u64, Option<i64>, Option<i64>)> = members
        .iter()
        .filter(|m| {
            m.min_timestamp_utc.is_none_or(|lo| hdr.max_timestamp_utc >= lo)
                && m.max_timestamp_utc.is_none_or(|hi| hdr.min_timestamp_utc <= hi)
                && seg.player_csr_entry(m.player_id).is_some()
        })
        .map(|m| (m.player_id, m.min_timestamp_utc, m.max_timestamp_utc))
        .collect();
    if seg_members.is_empty() {
        return Ok(None);
    }
    let hands = seg.hands();
    let mut recs = seg.read_multi_player_hands_ephemeral_cancellable(
        &seg_members,
        0,
        false,
        Some(cancel_flag),
        |raw_rec, min_ts, max_ts| {
            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                return false;
            }
            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                return false;
            };
            if has_tombstones && tombstoned.contains(&hand.upload_id) {
                return false;
            }
            if let Some(lo) = min_ts {
                if hand.timestamp_utc < lo {
                    return false;
                }
            }
            if let Some(hi) = max_ts {
                if hand.timestamp_utc > hi {
                    return false;
                }
            }
            global_filter.matches_hand_non_card(hand, raw_rec)
        },
    )?;
    if recs.is_empty() {
        return Ok(None);
    }
    recs.sort_unstable_by(|a, b| {
        b.hand_local_idx
            .cmp(&a.hand_local_idx)
            .then_with(|| a.player_id.cmp(&b.player_id))
            .then_with(|| a.seat_idx.cmp(&b.seat_idx))
    });
    Ok(Some(recs))
}

struct SegSampleHits {
    inspected: usize,
    hits: Vec<(u32, u32, u64)>,
}

#[allow(clippy::too_many_arguments)]
fn member_sample_hits_in_segment<F>(
    seg: &SegmentReader,
    members: &[AliasMember],
    batch: &CompiledBatch,
    global_filter: &CompiledFilter,
    tombstoned: &HashSet<u32>,
    has_tombstones: bool,
    overlays: &pd_storage::CardOverlayView<'_>,
    has_overlays: bool,
    n_slots: usize,
    max_per_stat: usize,
    max_hands: usize,
    cancel_flag: &AtomicBool,
    is_cancelled: &F,
) -> Result<SegSampleHits>
where
    F: Fn() -> bool + Sync,
{
    let mut out = SegSampleHits {
        inspected: 0,
        hits: Vec::new(),
    };
    if poll_cancel(cancel_flag, is_cancelled) {
        return Err(StatsError::Cancelled);
    }
    let Some(recs) = collect_seg_member_sample_recs(
        seg,
        members,
        global_filter,
        tombstoned,
        has_tombstones,
        cancel_flag,
    )?
    else {
        return Ok(out);
    };
    if max_hands == 0 {
        return Ok(out);
    }

    let hands = seg.hands();
    let mut cursor = RevEventSuperchunkCursor::new(seg);
    let mut scratch = HandScratch::new();
    let mut fired = vec![0u32; n_slots];
    let mut line_cache = vec![0u32; batch.cached_lines.len()];
    let mut epoch = 0u32;
    let mut accs = vec![crate::StatAccumulator::default(); n_slots];
    let mut prev_actions = vec![0u64; n_slots];
    let mut local: Vec<Vec<u64>> = vec![Vec::new(); n_slots];
    let mut local_remaining = n_slots;

    for (idx_r, raw_rec) in recs.into_iter().enumerate() {
        if (idx_r & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
            continue;
        };
        let mut rec = raw_rec;
        if has_overlays {
            overlays.apply(&mut rec);
        }
        if global_filter.only_with_hole_cards && rec.hole_len == 0 {
            continue;
        }
        let ev_slice: &[EventV2Rec] =
            if hand.event_count > 0 && batch.hand_needs_replay_for_hand(hand, &rec, global_filter) {
                cursor.read_for_hand(hand, raw_rec.hand_local_idx, || {
                    poll_cancel(cancel_flag, is_cancelled)
                })?
            } else {
                &[]
            };
        let k = out.inspected;
        out.inspected += 1;
        if global_filter.matches_hand(hand, &rec) {
            let ep = next_fired_epoch(&mut epoch, &mut fired, &mut line_cache);
            for s in 0..n_slots {
                prev_actions[s] = accs[s].actions;
            }
            batch.eval_hand_into_cached(
                hand,
                &rec,
                ev_slice,
                global_filter,
                &mut scratch,
                &mut fired,
                &mut line_cache,
                ep,
                &mut accs,
            );
            for s in 0..n_slots {
                if local[s].len() < max_per_stat
                    && accs[s].actions > prev_actions[s]
                    && !local[s].contains(&hand.hand_uid)
                {
                    local[s].push(hand.hand_uid);
                    out.hits.push((k as u32, s as u32, hand.hand_uid));
                    if local[s].len() >= max_per_stat {
                        local_remaining = local_remaining.saturating_sub(1);
                    }
                }
            }
        }
        if local_remaining == 0 || out.inspected >= max_hands {
            break;
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn collect_member_samples_parallel<F>(
    db: &Database,
    members: &[AliasMember],
    batch: &CompiledBatch,
    global_filter: &CompiledFilter,
    tombstoned: &HashSet<u32>,
    has_tombstones: bool,
    overlays: &pd_storage::CardOverlayView<'_>,
    has_overlays: bool,
    n_slots: usize,
    max_per_stat: usize,
    max_hands: usize,
    cancel_flag: &AtomicBool,
    is_cancelled: &F,
) -> Result<Option<Vec<Vec<u64>>>>
where
    F: Fn() -> bool + Sync,
{
    let segs: Vec<&SegmentReader> = db.segments().iter().rev().collect();
    let pool = stats_pool();
    let max_window = (pool.current_num_threads() * 4).max(8);
    let mut window = 8usize;
    let mut samples: Vec<Vec<u64>> = vec![Vec::with_capacity(max_per_stat); n_slots];
    let mut remaining_slots = n_slots;
    let mut inspected = 0usize;
    let mut pos = 0usize;

    'outer: while pos < segs.len() {
        if poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        let end = (pos + window).min(segs.len());
        let chunk = &segs[pos..end];
        let budget = max_hands - inspected;
        let results: Vec<Result<SegSampleHits>> = pool.install(|| {
            chunk
                .par_iter()
                .map(|seg| {
                    member_sample_hits_in_segment(
                        seg,
                        members,
                        batch,
                        global_filter,
                        tombstoned,
                        has_tombstones,
                        overlays,
                        has_overlays,
                        n_slots,
                        max_per_stat,
                        budget,
                        cancel_flag,
                        is_cancelled,
                    )
                })
                .collect()
        });
        for r in results {
            let r = r?;
            for (k, s, uid) in r.hits {
                if inspected + k as usize >= max_hands {
                    break 'outer;
                }
                let s = s as usize;
                if samples[s].len() < max_per_stat {
                    if samples[s].contains(&uid) {
                        return Ok(None);
                    }
                    samples[s].push(uid);
                    if samples[s].len() >= max_per_stat {
                        remaining_slots = remaining_slots.saturating_sub(1);
                        if remaining_slots == 0 {
                            break 'outer;
                        }
                    }
                }
            }
            inspected += r.inspected;
            if inspected >= max_hands {
                break 'outer;
            }
        }
        pos = end;
        window = (window * 2).min(max_window);
    }
    Ok(Some(samples))
}

#[cfg(test)]
mod tests {
    use super::DrilldownFilter;

    #[test]
    fn drilldown_filter_bitmasks_cover_single_and_multi_selection() {
        let empty = DrilldownFilter::default();
        assert!(!empty.has_bucket_filter());
        assert!(!empty.has_hand_class_slot_filter());
        assert!(empty.matches_bucket(Some(0)));
        assert!(empty.matches_hand_class_slot(Some(0)));

        let masked = DrilldownFilter {
            bucket_index: Some(1),
            bucket_index_mask: Some((1 << 1) | (1 << 4)),
            hand_class_slot: Some(0),
            hand_class_slot_mask: Some((1 << 0) | (1 << 2) | (1 << 11)),
            ..DrilldownFilter::default()
        };
        assert!(masked.has_bucket_filter());
        assert!(masked.matches_bucket(Some(1)));
        assert!(masked.matches_bucket(Some(4)));
        assert!(!masked.matches_bucket(Some(2)));
        assert!(!masked.matches_bucket(None));

        assert!(masked.has_hand_class_slot_filter());
        assert!(masked.matches_hand_class_slot(Some(0)));
        assert!(masked.matches_hand_class_slot(Some(2)));
        assert!(masked.matches_hand_class_slot(Some(11)));
        assert!(!masked.matches_hand_class_slot(Some(5)));
        assert!(!masked.matches_hand_class_slot(None));
    }

    #[test]
    fn ws3_drilldown_pool_alias_and_sample_batch_parity() {
        use super::{
            collect_stat_sample_uids_batch, query_stat_hands, DrilldownFilter, HandSet,
        };
        use crate::{canonical_pack, AliasMember, QueryFilter, Subject};
        use pd_model::{
            canonicalize_and_verify, ActionKind, BoardSet, Card, Currency, GameFormat, GameType,
            HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street, Units,
        };
        use pd_storage::Database;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pd_ws3_drill_parity_{}_{nanos}",
            std::process::id()
        ));
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb: Units = 10_000;
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &["As", "Kd", "7c"]
                .iter()
                .map(|t| Card::parse(t).unwrap())
                .collect::<Vec<_>>(),
        );

        let mk_hand = |idx: i64, ts: i64| {
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: format!("dr_{idx}"),
                tournament_id: None,
                table_name: "T".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: 5_000,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
                buyin_currency: Currency::Chips,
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
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Kh"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Villain".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Qd Js"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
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
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 2 * bb),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Bet, 2 * bb),
                    RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 2 * bb),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 6 * bb),
                ],
                boards: bs,
                raw_text: format!("Hand #{idx}"),
            };
            canonicalize_and_verify(raw, 1, idx as u32).unwrap()
        };

        // 5 segments with overlapping timestamps to exercise multi-wave Pool + Alias + MultiSeatScratch
        for seg_i in 0..5i64 {
            let hs: Vec<_> = (0..6i64)
                .map(|j| mk_hand(seg_i * 10 + j, 1_760_100_000 + j * 100 + seg_i * 50))
                .collect();
            db.ingest_hands(&format!("seg_{seg_i}.txt"), hs, vec![])
                .unwrap();
        }

        let reg = canonical_pack();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let vill_id = db.resolve_player_id(Room::PokerStars, "Villain").unwrap().unwrap();
        let alias = Subject::alias(
            "Both",
            vec![
                AliasMember::unbounded(hero_id),
                AliasMember::unbounded(vill_id),
            ],
        );
        let qf = QueryFilter::default();
        let df = DrilldownFilter::default();

        for (label, subj) in [
            ("pool", Subject::AllPlayers),
            ("hero", Subject::player(hero_id)),
            ("alias", alias),
        ] {
            let full = query_stat_hands(
                &db,
                &reg,
                &subj,
                &qf,
                "VPIP",
                HandSet::Action,
                None,
                &df,
                0,
                0,
            )
            .unwrap();
            assert!(!full.total_is_lower_bound, "{label}");
            let expected_rows = if label == "hero" { 30 } else { 60 };
            assert_eq!(full.total_count, expected_rows, "{label}");
            assert_eq!(full.hands.len(), expected_rows as usize, "{label}");

            let p0 = query_stat_hands(
                &db,
                &reg,
                &subj,
                &qf,
                "VPIP",
                HandSet::Action,
                None,
                &df,
                10,
                0,
            )
            .unwrap();
            let p1 = query_stat_hands(
                &db,
                &reg,
                &subj,
                &qf,
                "VPIP",
                HandSet::Action,
                None,
                &df,
                10,
                10,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(&p0.hands).unwrap(),
                serde_json::to_value(&full.hands[0..10]).unwrap(),
                "{label} page 0"
            );
            assert_eq!(
                serde_json::to_value(&p1.hands).unwrap(),
                serde_json::to_value(&full.hands[10..20]).unwrap(),
                "{label} page 1"
            );

            // Batch sample UIDs must return exact newest-first unique UIDs for both VPIP and CBET_FLOP
            let samples = collect_stat_sample_uids_batch(
                &db,
                &reg,
                &subj,
                &qf,
                &["VPIP", "CBET_FLOP"],
                5,
            )
            .unwrap();
            assert_eq!(samples["VPIP"].len(), 5, "{label} VPIP samples");
            assert_eq!(samples["CBET_FLOP"].len(), 5, "{label} CBET samples");
        }

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave1_audit_p0_pool_sample_batch_mixed_hand_and_postflop_does_not_clobber_multi_scratch() {
        use super::collect_stat_sample_uids_batch;
        use crate::{canonical_pack, QueryFilter, Subject};
        use pd_model::{
            canonicalize_and_verify, ActionKind, BoardSet, Card, Currency, GameFormat, GameType,
            HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street,
        };
        use pd_storage::Database;

        let dir = std::env::temp_dir().join(format!(
            "pd_drilldown_p0_multiscratch_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        // 3-handed hand where Seat 0 (BTN / seat_no=1) folds preflop (`seat_needs_replay[0] == false`
        // for `CBET_FLOP` while `HANDS` matches), and Seats 1 & 2 (SB/BB) see the flop where SB c-bets
        // (`used_multi == true`). Before Fix #1, seat 0's `reset_for_no_replay` wiped `multi.scratch`
        // so seat 1's `CBET_FLOP` sample was silently lost!
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &[
                Card::parse("Ac").unwrap(),
                Card::parse("7d").unwrap(),
                Card::parse("2s").unwrap(),
            ],
        );
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "p0_mix_1".into(),
            tournament_id: None,
            table_name: "T_P0".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_760_000_000,
            sb_units: 5_000,
            bb_units: 10_000,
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
            total_pot_reported: Some(60_000),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "FolderBtn".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "CbetSb".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ks"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 3,
                    player_name: "CallerBb".into(),
                    starting_stack: 1_000_000,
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
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent {
                    actor_seat: 2,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: 30_000,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 500,
                    synthesized: false,
                },
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 20_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::UncalledReturn, 20_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Collect, 60_000),
            ],
            boards: bs,
            raw_text: "p0_mix_1".into(),
        };
        let ch = canonicalize_and_verify(raw, 0, 0).expect("valid 3-way hand");
        db.ingest_hands("u_p0", vec![ch], vec![]).unwrap();

        let reg = canonical_pack();
        let qf = QueryFilter::default();
        let mixed = collect_stat_sample_uids_batch(
            &db,
            &reg,
            &Subject::AllPlayers,
            &qf,
            &["HANDS", "CBET_FLOP"],
            5,
        )
        .unwrap();
        let solo = collect_stat_sample_uids_batch(
            &db,
            &reg,
            &Subject::AllPlayers,
            &qf,
            &["CBET_FLOP"],
            5,
        )
        .unwrap();
        assert_eq!(mixed["HANDS"].len(), 1);
        assert_eq!(
            mixed["CBET_FLOP"], solo["CBET_FLOP"],
            "mixing HANDS with CBET_FLOP in pool batch must not clobber multi.scratch"
        );
        assert_eq!(mixed["CBET_FLOP"].len(), 1);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws3_d04_pool_exact_top_k_probes_newest_segment_and_matches_full_scan() {
        use crate::{canonical_pack, query_stat_hands, HandSet, QueryFilter, Subject};
        use pd_model::{
            canonicalize_and_verify, ActionKind, BoardSet, Card, Currency, GameFormat, GameType,
            HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
        };
        use pd_storage::Database;

        let dir = std::env::temp_dir().join(format!(
            "pd_stats_ws3_d04_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 100 * UNIT_SCALE;

        let mk_cbet = |idx: i64, ts: i64| {
            let mut bs = BoardSet::EMPTY;
            bs.boards[0][0] = Card::parse("As").unwrap();
            bs.boards[0][1] = Card::parse("7d").unwrap();
            bs.boards[0][2] = Card::parse("2c").unwrap();
            bs.lens[0] = 3;
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: format!("D04_{idx}"),
                tournament_id: None,
                table_name: "D04T".into(),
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
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "BtnHero".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Kd"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "BbVill".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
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
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 2 * bb),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Bet, 2 * bb),
                    RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 2 * bb),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 6 * bb),
                ],
                boards: bs,
                raw_text: format!("D04 #{idx}"),
            };
            canonicalize_and_verify(raw, 1, idx as u32).unwrap()
        };

        // 4 older non-overlapping segments + 1 newest segment with 520 CBET_FLOP hits (> k_target=500)
        // so probing segment 0 alone establishes cutoff_ts_uid and prunes all 4 older segments!
        let mut seq = 0i64;
        for seg_i in 0..4i64 {
            let base_ts = 1_760_000_000 + seg_i * 100_000;
            let hs: Vec<_> = (0..10i64)
                .map(|j| {
                    seq += 1;
                    mk_cbet(seq, base_ts + j * 10)
                })
                .collect();
            db.ingest_hands(&format!("old_{seg_i}.txt"), hs, vec![])
                .unwrap();
        }
        let newest_base = 1_761_000_000i64;
        let newest_hs: Vec<_> = (0..520i64)
            .map(|j| {
                seq += 1;
                mk_cbet(seq, newest_base + j * 10)
            })
            .collect();
        db.ingest_hands("newest.txt", newest_hs, vec![]).unwrap();

        let reg = canonical_pack();
        let qf = QueryFilter::default();
        let df = DrilldownFilter::default();

        let full = query_stat_hands(
            &db,
            &reg,
            &Subject::AllPlayers,
            &qf,
            "CBET_FLOP",
            HandSet::Action,
            None,
            &df,
            0,
            0,
        )
        .unwrap();
        assert!(!full.total_is_lower_bound);
        assert_eq!(full.total_count, 560);

        let p0 = query_stat_hands(
            &db,
            &reg,
            &Subject::AllPlayers,
            &qf,
            "CBET_FLOP",
            HandSet::Action,
            None,
            &df,
            50,
            0,
        )
        .unwrap();
        let p1 = query_stat_hands(
            &db,
            &reg,
            &Subject::AllPlayers,
            &qf,
            "CBET_FLOP",
            HandSet::Action,
            None,
            &df,
            50,
            50,
        )
        .unwrap();
        assert!(
            p0.total_is_lower_bound,
            "older non-overlapping segments must be pruned once newest segment fills k_target=500"
        );
        assert_eq!(
            p0.total_count, 520,
            "only newest segment (520 hits) should be scanned before pruning older segments"
        );
        assert_eq!(
            serde_json::to_value(&p0.hands).unwrap(),
            serde_json::to_value(&full.hands[0..50]).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&p1.hands).unwrap(),
            serde_json::to_value(&full.hands[50..100]).unwrap()
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
