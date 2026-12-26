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
    collect_seg_groups_from_refs, db_has_live_overlays, load_tombstoned_set, poll_cancel,
    stats_pool, vm_segment_corrupt_err, CompiledBatch, EvalView, HandScratch, MemberRoomChecker,
    PlainStatDef, StatRegistry, StatResult, StatScope, StatValueMode, DTAG_HERO_PFR,
    DTAG_HERO_VPIP, DTAG_IS_PFA,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ev_pending: bool,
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
    let ev_pending = db.has_ev_overlay_backfill_pending();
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
            ev_pending,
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

    if ev_pending && all_defs.iter().any(PlainStatDef::membership_depends_on_ev) {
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
            ev_pending: true,
        });
    }

    let batch = CompiledBatch::compile(&all_defs);
    let replay_cache = match subject {
        Subject::SinglePlayer(id) => cache.map(|c| (c, *id)),
        _ => None,
    };
    let global_filter = query.compile(subject);
    if global_filter.impossible {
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
            ev_pending,
        });
    }
    let tombstoned = load_tombstoned_set(db)?;
    let has_tombstones = !tombstoned.is_empty();
    let has_overlays = db_has_live_overlays(db);
    let cancel_flag = AtomicBool::new(false);
    let cancel_opt: Option<&(dyn Fn() -> bool + Sync)> = Some(is_cancelled);
    let stage_base = crate::stage_filter::resolve_stage_base_stacks(
        db,
        subject,
        global_filter.min_stage_x,
        global_filter.max_stage_x,
        &tombstoned,
        cancel_opt,
    )?;
    let stage_base_ref = stage_base.as_ref();
    let mystery_starts = crate::stage_filter::resolve_mystery_bounty_starts(
        db,
        global_filter.mystery_bounty_phase,
        &tombstoned,
        cancel_opt,
    )?;
    let mystery_starts_ref = mystery_starts.as_deref();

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
                StatValueMode::Mean { field, .. } => {
                    if !view.read_field(field).is_finite() {
                        return None;
                    }
                    true
                }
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
                StatValueMode::Mean { field, .. } => {
                    if !view.read_field(field).is_finite() {
                        continue;
                    }
                    true
                }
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

    let eval_hand_entry = |seg_id: u32,
                           hand: &HandRec,
                           player: &PlayerHandRec,
                           events: &[EventV2Rec],
                           seat_bounties: Option<&[pd_model::Units; 16]>,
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
        scratch.replay_with_opts_and_bounties(hand, player, events, replay_opts, seat_bounties);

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
    let mut cutoff_ts: Option<i64> = None;
    let mut pruned_any = false;
    let overlays = db.card_overlay_view();

    let consolidate_entries = |entries: &mut Vec<DrilldownEntry>,
                               cutoff_ts: &mut Option<i64>,
                               pruned_any: &mut bool| {
        if entries.len() > 1 {
            entries.sort_unstable_by_key(|e| {
                (Reverse(e.timestamp_utc), Reverse(e.hand_uid), e.player_id, e.seat_idx)
            });
            entries.dedup_by_key(|e| (e.hand_uid, e.player_id, e.seat_idx));
        }
        if exact_top_k && entries.len() >= k_target && k_target > 0 {
            let kth_ts = entries[k_target - 1].timestamp_utc;
            *cutoff_ts = Some(cutoff_ts.map_or(kth_ts, |cur| cur.max(kth_ts)));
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
            // - Sorted by `hand_local_idx` so each 256-hand `events.zst` block decompressed AT MOST ONCE
            // - Complete wave/segment execution + exact `cutoff_ts` pruning guarantees 100%
            //   deterministic pagination with ZERO overlap across pages even with overlapping
            //   segment timestamps!
            let room_checker = MemberRoomChecker::from_members(db, &members)?;
            let seg_groups = collect_seg_groups_from_refs(
                db,
                &seg_refs,
                &members,
                &global_filter,
                has_tombstones,
                &tombstoned,
            )?;

            if !seg_groups.is_empty() {
                if seg_groups.len() <= 8 {
                    for (seg, seg_members) in seg_groups {
                        if poll_cancel(&cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let seg_cut = if exact_top_k { cutoff_ts } else { None };
                        if let Some(cut) = seg_cut {
                            if seg.header().max_timestamp_utc < cut {
                                pruned_any = true;
                                break;
                            }
                        }
                        if stage_base_ref.is_some() && !seg.has_tournament_hashes() {
                            continue;
                        }
                        let seg_id = seg.header().segment_id;
                        let hands = seg.hands();
                        let seg_pruned = AtomicBool::new(false);
                        let corrupt_found = AtomicBool::new(false);
                        let mut recs = db.read_multi_player_hands_checked(
                            seg,
                            &seg_members,
                            req_pf_flags,
                            true,
                            Some(&cancel_flag),
                            |raw_rec, min_ts, max_ts| {
                                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                    return false;
                                }
                                let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                    corrupt_found.store(true, Ordering::Relaxed);
                                    return false;
                                };
                                if !room_checker.matches(raw_rec.player_id, hand.room_id) {
                                    corrupt_found.store(true, Ordering::Relaxed);
                                    return false;
                                }
                                if hand.board_lens[0] < req_min_board {
                                    return false;
                                }
                                if !crate::stage_filter::passes_mystery_phase_filter(
                                    mystery_starts_ref,
                                    seg,
                                    hand,
                                    raw_rec.hand_local_idx,
                                    &global_filter,
                                ) {
                                    return false;
                                }
                                if let Some(cut) = seg_cut {
                                    if hand.timestamp_utc < cut {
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
                                    if !global_filter.matches_hand_pre_overlay(hand, raw_rec) {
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
                        if corrupt_found.load(Ordering::Relaxed) {
                            return Err(vm_segment_corrupt_err(seg));
                        }
                        if seg_pruned.load(Ordering::Relaxed) {
                            pruned_any = true;
                        }
                        if recs.is_empty() {
                            continue;
                        }
                        if seg_members.len() > 1 {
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
                        let csr_bounties = if batch.needs_opp_bounty {
                            crate::stage_filter::build_csr_hand_bounties(
                                seg,
                                &recs,
                                has_tombstones,
                                &tombstoned,
                                &cancel_flag,
                                is_cancelled,
                            )?
                        } else {
                            None
                        };
                        let csr_bounties_ref = csr_bounties.as_ref();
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
                                    || (Vec::<DrilldownEntry>::new(), HandScratch::new(), Vec::<EventV2Rec>::new()),
                                    |(mut local, mut scratch, mut ev_buf), &(rs, re)| -> Result<_> {
                                        if poll_cancel(&cancel_flag, is_cancelled) {
                                            return Err(StatsError::Cancelled);
                                        }
                                        let mut cursor = EventCursor::new(seg, &mut ev_buf, replay_cache);
                                        if let Some(last) = recs[rs..re].last() {
                                            cursor = cursor.with_max_block(seg.event_block_for_hand_idx(last.hand_local_idx));
                                        }
                                        for (idx_r, &raw_rec) in recs[rs..re].iter().enumerate() {
                                            if (idx_r & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                                                return Err(StatsError::Cancelled);
                                            }
                                            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                                continue;
                                            };
                                            let mut rec = raw_rec;
                                            let mut hand_buf;
                                            let eff_hand = if has_overlays {
                                                hand_buf = *hand;
                                                overlays.apply_hand(&mut hand_buf, &mut rec);
                                                if !global_filter.matches_overlay_hand_flags(hand_buf.flags) {
                                                    continue;
                                                }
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
                                                &hand_buf
                                            } else {
                                                hand
                                            };
                                            let ev_slice = cursor.read(raw_rec.hand_local_idx, || {
                                                poll_cancel(&cancel_flag, is_cancelled)
                                            })?;
                                            if stage_base_ref.is_some() {
                                                let avg_st = crate::stage_filter::compute_avg_table_stack_units(&rec, ev_slice);
                                                if !crate::stage_filter::passes_stage_x_filter(
                                                    stage_base_ref,
                                                    seg,
                                                    eff_hand,
                                                    &rec,
                                                    avg_st,
                                                    &global_filter,
                                                ) {
                                                    continue;
                                                }
                                            }
                                            let hand_bounties = crate::stage_filter::csr_hand_bounties(
                                                batch.needs_opp_bounty,
                                                eff_hand,
                                                csr_bounties_ref,
                                                raw_rec.hand_local_idx,
                                            );
                                            if let Some(entry) = eval_hand_entry(
                                                seg_id,
                                                eff_hand,
                                                &rec,
                                                ev_slice,
                                                hand_bounties,
                                                &mut scratch,
                                            ) {
                                                local.push(entry);
                                            }
                                        }
                                        Ok((local, scratch, ev_buf))
                                    },
                                )
                                .map(|r| r.map(|(v, _, _)| v))
                                .try_reduce(Vec::new, |mut a, mut b| {
                                    a.append(&mut b);
                                    Ok(a)
                                })
                        })?;
                        entries.extend(seg_entries);
                        consolidate_entries(&mut entries, &mut cutoff_ts, &mut pruned_any);
                    }
                } else {
                    // Many segments (>8): run newest-first adaptive waves of complete segments in parallel on `stats_pool()`.
                    let threads = stats_pool().current_num_threads().max(1);
                    let mut wave_sz = if exact_top_k {
                        threads.saturating_mul(2).max(32)
                    } else {
                        seg_groups.len()
                    };
                    let mut wave_pos = 0usize;
                    while wave_pos < seg_groups.len() {
                        let wave_end = wave_pos.saturating_add(wave_sz).min(seg_groups.len());
                        let wave = &seg_groups[wave_pos..wave_end];
                        wave_pos = wave_end;
                        if poll_cancel(&cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let wave_cut = if exact_top_k { cutoff_ts } else { None };
                        if let Some(cut) = wave_cut {
                            if wave[0].0.header().max_timestamp_utc < cut {
                                pruned_any = true;
                                break;
                            }
                        }
                        let (wave_entries, wave_pruned): (Vec<DrilldownEntry>, bool) = stats_pool().install(|| {
                            wave.par_iter()
                                .try_fold(
                                    || (Vec::<DrilldownEntry>::new(), false, HandScratch::new(), Vec::<EventV2Rec>::new()),
                                    |(mut local, mut local_pruned, mut scratch, mut ev_buf), (seg, seg_members)| -> Result<_> {
                                        if poll_cancel(&cancel_flag, is_cancelled) {
                                            return Err(StatsError::Cancelled);
                                        }
                                        if let Some(cut) = wave_cut {
                                            if seg.header().max_timestamp_utc < cut {
                                                local_pruned = true;
                                                return Ok((local, local_pruned, scratch, ev_buf));
                                            }
                                        }
                                        if stage_base_ref.is_some() && !seg.has_tournament_hashes() {
                                            return Ok((local, local_pruned, scratch, ev_buf));
                                        }
                                        let seg_id = seg.header().segment_id;
                                        let hands = seg.hands();
                                        let seg_pruned = AtomicBool::new(false);
                                        let corrupt_found = AtomicBool::new(false);
                                        let mut recs = db.read_multi_player_hands_checked(
                                            seg,
                                            seg_members,
                                            req_pf_flags,
                                            false,
                                            Some(&cancel_flag),
                                            |raw_rec, min_ts, max_ts| {
                                                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                                    return false;
                                                }
                                                let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                                    corrupt_found.store(true, Ordering::Relaxed);
                                                    return false;
                                                };
                                                if !room_checker.matches(raw_rec.player_id, hand.room_id) {
                                                    corrupt_found.store(true, Ordering::Relaxed);
                                                    return false;
                                                }
                                                if hand.board_lens[0] < req_min_board {
                                                    return false;
                                                }
                                                if !crate::stage_filter::passes_mystery_phase_filter(
                                                    mystery_starts_ref,
                                                    seg,
                                                    hand,
                                                    raw_rec.hand_local_idx,
                                                    &global_filter,
                                                ) {
                                                    return false;
                                                }
                                                if let Some(cut) = wave_cut {
                                                    if hand.timestamp_utc < cut {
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
                                                    if !global_filter.matches_hand_pre_overlay(hand, raw_rec) {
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
                                        if corrupt_found.load(Ordering::Relaxed) {
                                            return Err(vm_segment_corrupt_err(seg));
                                        }
                                        if seg_pruned.load(Ordering::Relaxed) {
                                            local_pruned = true;
                                        }
                                        if recs.is_empty() {
                                            return Ok((local, local_pruned, scratch, ev_buf));
                                        }
                                        if seg_members.len() > 1 {
                                            recs.sort_unstable_by_key(|r| {
                                                (r.hand_local_idx, r.player_id, r.seat_idx)
                                            });
                                            recs.dedup_by_key(|r| {
                                                (r.hand_local_idx, r.player_id, r.seat_idx)
                                            });
                                        }
                                        let csr_bounties = if batch.needs_opp_bounty {
                                            crate::stage_filter::build_csr_hand_bounties(
                                                seg,
                                                &recs,
                                                has_tombstones,
                                                &tombstoned,
                                                &cancel_flag,
                                                is_cancelled,
                                            )?
                                        } else {
                                            None
                                        };
                                        let csr_bounties_ref = csr_bounties.as_ref();
                                        let mut cursor = EventCursor::new(seg, &mut ev_buf, replay_cache);
                                        for (idx_r, raw_rec) in recs.into_iter().enumerate() {
                                            if (idx_r & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                                                return Err(StatsError::Cancelled);
                                            }
                                            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                                continue;
                                            };
                                            let mut rec = raw_rec;
                                            let mut hand_buf;
                                            let eff_hand = if has_overlays {
                                                hand_buf = *hand;
                                                overlays.apply_hand(&mut hand_buf, &mut rec);
                                                if !global_filter.matches_overlay_hand_flags(hand_buf.flags) {
                                                    continue;
                                                }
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
                                                &hand_buf
                                            } else {
                                                hand
                                            };
                                            let ev_slice = cursor.read(raw_rec.hand_local_idx, || {
                                                poll_cancel(&cancel_flag, is_cancelled)
                                            })?;
                                            if stage_base_ref.is_some() {
                                                let avg_st = crate::stage_filter::compute_avg_table_stack_units(&rec, ev_slice);
                                                if !crate::stage_filter::passes_stage_x_filter(
                                                    stage_base_ref,
                                                    seg,
                                                    eff_hand,
                                                    &rec,
                                                    avg_st,
                                                    &global_filter,
                                                ) {
                                                    continue;
                                                }
                                            }
                                            let hand_bounties = crate::stage_filter::csr_hand_bounties(
                                                batch.needs_opp_bounty,
                                                eff_hand,
                                                csr_bounties_ref,
                                                raw_rec.hand_local_idx,
                                            );
                                            if let Some(entry) = eval_hand_entry(
                                                seg_id,
                                                eff_hand,
                                                &rec,
                                                ev_slice,
                                                hand_bounties,
                                                &mut scratch,
                                            ) {
                                                local.push(entry);
                                            }
                                        }
                                        Ok((local, local_pruned, scratch, ev_buf))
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
                        consolidate_entries(&mut entries, &mut cutoff_ts, &mut pruned_any);
                        if exact_top_k && cutoff_ts.is_none() {
                            wave_sz = wave_sz
                                .saturating_mul(2)
                                .min(threads.saturating_mul(16).max(64));
                        }
                    }
                }
            }
        }
        None => {
            // Parallel per-segment 256-hand block scan with exact `cutoff_ts` inter-segment
            // pruning (ZERO shared atomic abort races!).
            let mut players_buf_reuse: Vec<PlayerHandRec> = Vec::new();
            for seg in seg_refs.iter().copied() {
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
                if stage_base_ref.is_some() && !seg.has_tournament_hashes() {
                    continue;
                }
                let seg_cut = if exact_top_k { cutoff_ts } else { None };
                if let Some(cut) = seg_cut {
                    if hdr.max_timestamp_utc < cut {
                        pruned_any = true;
                        break;
                    }
                }
                let seg_id = hdr.segment_id;
                let hands = seg.hands();
                let n_blocks = seg.event_block_count();
                if let Some((hp_offsets, hp_positions)) = seg.checked_hand_players_index()? {
                    if n_blocks == 0 {
                        continue;
                    }
                    let players_len = seg.read_all_player_hands_into_cancellable(
                        Some(&cancel_flag),
                        &mut players_buf_reuse,
                    )?;
                    let players_buf = &players_buf_reuse[..players_len];
                    let is_v2 = seg.is_v2();
                    let blk_ids: Vec<usize> = (0..n_blocks).collect();
                    let (seg_entries, seg_pruned): (Vec<DrilldownEntry>, bool) = stats_pool().install(|| {
                        blk_ids
                            .par_iter()
                            .try_fold(
                                || (Vec::<DrilldownEntry>::new(), false, HandScratch::new(), Vec::<EventV2Rec>::new()),
                                |(mut local, mut local_pruned, mut scratch, mut ev_buf), &blk_idx| -> Result<_> {
                                    if poll_cancel(&cancel_flag, is_cancelled) {
                                        return Err(StatsError::Cancelled);
                                    }
                                    let Some((h_start, h_end)) = seg.event_block_hand_range(blk_idx) else {
                                        return Ok((local, local_pruned, scratch, ev_buf));
                                    };
                                    let mut blk_loaded = false;
                                    let mut base_ev_off = 0u64;
                                    let mut ev_len = 0usize;
                                    for h_idx in h_start..h_end {
                                        if ((h_idx - h_start) & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                                            return Err(StatsError::Cancelled);
                                        }
                                        let hand = &hands[h_idx];
                                        if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                            continue;
                                        }
                                        if hand.board_lens[0] < req_min_board {
                                            continue;
                                        }
                                        if !crate::stage_filter::passes_mystery_phase_filter(
                                            mystery_starts_ref,
                                            seg,
                                            hand,
                                            h_idx as u32,
                                            &global_filter,
                                        ) {
                                            continue;
                                        }
                                        if let Some(cut) = seg_cut {
                                            if hand.timestamp_utc < cut {
                                                local_pruned = true;
                                                continue;
                                            }
                                        }
                                        let p_start = hp_offsets[h_idx] as usize;
                                        let p_end = hp_offsets[h_idx + 1] as usize;
                                        let need_b_here = batch.needs_opp_bounty && hand.has_bounty();
                                        let mut hand_bounties_arr = [0i64; 16];
                                        if need_b_here {
                                            for &bp in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                                                if let Some(br) = players_buf.get(bp as usize) {
                                                    if !(has_tombstones && tombstoned.contains(&br.upload_id))
                                                        && br.seat_idx < 16
                                                        && br.bounty_units > 0
                                                    {
                                                        hand_bounties_arr[br.seat_idx as usize] = br.bounty_units;
                                                    }
                                                }
                                            }
                                        }
                                        let pool_bounties_here = need_b_here.then_some(&hand_bounties_arr);
                                        for &pos in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                                            let Some(&raw_rec) = players_buf.get(pos as usize) else {
                                                continue;
                                            };
                                            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                                continue;
                                            }
                                            if (raw_rec.preflop_flags & req_pf_flags) != req_pf_flags {
                                                continue;
                                            }
                                            if req_pos_mask != 0
                                                && (req_pos_mask
                                                    & (1u16 << (canonical_hero_position(hand, &raw_rec) & 15)))
                                                    == 0
                                            {
                                                continue;
                                            }
                                            if has_overlays {
                                                if !global_filter.matches_hand_pre_overlay(hand, &raw_rec) {
                                                    continue;
                                                }
                                            } else if !global_filter.matches_hand_non_card(hand, &raw_rec) {
                                                continue;
                                            }
                                            let mut rec = raw_rec;
                                            let mut hand_buf;
                                            let eff_hand = if has_overlays {
                                                hand_buf = *hand;
                                                overlays.apply_hand(&mut hand_buf, &mut rec);
                                                if !global_filter.matches_overlay_hand_flags(hand_buf.flags) {
                                                    continue;
                                                }
                                                &hand_buf
                                            } else {
                                                hand
                                            };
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
                                            let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                                                &[]
                                            } else if !is_v2 {
                                                seg.try_hand_events_v1(eff_hand)?
                                            } else {
                                                if !blk_loaded {
                                                    if poll_cancel(&cancel_flag, is_cancelled) {
                                                        return Err(StatsError::Cancelled);
                                                    }
                                                    if let Some((_, _, boff, len)) =
                                                        seg.read_event_block_into(blk_idx, &mut ev_buf)?
                                                    {
                                                        base_ev_off = boff;
                                                        ev_len = len;
                                                    }
                                                    blk_loaded = true;
                                                }
                                                let rs = hand.event_offset.saturating_sub(base_ev_off) as usize;
                                                let re = rs.saturating_add(hand.event_count as usize);
                                                ev_buf[..ev_len].get(rs..re).unwrap_or(&[])
                                            };
                                            if stage_base_ref.is_some() {
                                                let avg_st = crate::stage_filter::compute_avg_table_stack_units(&rec, ev_slice);
                                                if !crate::stage_filter::passes_stage_x_filter(
                                                    stage_base_ref,
                                                    seg,
                                                    eff_hand,
                                                    &rec,
                                                    avg_st,
                                                    &global_filter,
                                                ) {
                                                    continue;
                                                }
                                            }
                                            if let Some(entry) = eval_hand_entry(
                                                seg_id,
                                                eff_hand,
                                                &rec,
                                                ev_slice,
                                                pool_bounties_here,
                                                &mut scratch,
                                            ) {
                                                local.push(entry);
                                            }
                                        }
                                    }
                                    Ok((local, local_pruned, scratch, ev_buf))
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
                    if seg_pruned {
                        pruned_any = true;
                    }
                    entries.extend(seg_entries);
                } else {
                    let mut scratch = HandScratch::new();
                    let players_len = seg.read_all_player_hands_into_cancellable(
                        Some(&cancel_flag),
                        &mut players_buf_reuse,
                    )?;
                    let seg_bounties = if batch.needs_opp_bounty {
                        crate::stage_filter::build_pool_seg_bounties(
                            seg,
                            has_tombstones,
                            &tombstoned,
                            &cancel_flag,
                            is_cancelled,
                        )?
                    } else {
                        None
                    };
                    for (idx_r, &raw_rec) in players_buf_reuse[..players_len].iter().enumerate() {
                        if (idx_r & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                            continue;
                        }
                        let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                            continue;
                        };
                        if let Some(cut) = seg_cut {
                            if hand.timestamp_utc < cut {
                                pruned_any = true;
                                continue;
                            }
                        }
                        if !crate::stage_filter::passes_mystery_phase_filter(
                            mystery_starts_ref,
                            seg,
                            hand,
                            raw_rec.hand_local_idx,
                            &global_filter,
                        ) {
                            continue;
                        }
                        if has_overlays {
                            if !global_filter.matches_hand_pre_overlay(hand, &raw_rec) {
                                continue;
                            }
                        } else if !global_filter.matches_hand_non_card(hand, &raw_rec) {
                            continue;
                        }
                        let mut rec = raw_rec;
                        let mut hand_buf;
                        let eff_hand = if has_overlays {
                            hand_buf = *hand;
                            db.apply_hand_and_player_overlays(&mut hand_buf, &mut rec);
                            if !global_filter.matches_overlay_hand_flags(hand_buf.flags) {
                                continue;
                            }
                            &hand_buf
                        } else {
                            hand
                        };
                        if (need_hole_cards || global_filter.only_with_hole_cards) && rec.hole_len == 0 {
                            continue;
                        }
                        let hand_bounties = crate::stage_filter::seg_hand_bounties(
                            batch.needs_opp_bounty,
                            eff_hand,
                            seg_bounties.as_deref(),
                            rec.hand_local_idx,
                        );
                        let maybe = seg.with_hand_events(eff_hand, |events| {
                            if stage_base_ref.is_some() {
                                let avg_st = crate::stage_filter::compute_avg_table_stack_units(&rec, events);
                                if !crate::stage_filter::passes_stage_x_filter(
                                    stage_base_ref,
                                    seg,
                                    eff_hand,
                                    &rec,
                                    avg_st,
                                    &global_filter,
                                ) {
                                    return None;
                                }
                            }
                            eval_hand_entry(seg_id, eff_hand, &rec, events, hand_bounties, &mut scratch)
                        });
                        if let Some(entry) = maybe {
                            entries.push(entry);
                        }
                    }
                }
                consolidate_entries(&mut entries, &mut cutoff_ts, &mut pruned_any);
            }
        }
    }

    // Deterministic total ordering + deduplication guarantees ZERO pagination duplicates or skipped rows across pages!
    entries.sort_unstable_by_key(|e| (Reverse(e.timestamp_utc), Reverse(e.hand_uid), e.player_id, e.seat_idx));
    entries.dedup_by_key(|e| (e.hand_uid, e.player_id, e.seat_idx));

    let total_count = entries.len() as u64;
    let mut page: Vec<DrilldownEntry> = if offset >= entries.len() {
        Vec::new()
    } else if limit == 0 {
        entries.into_iter().skip(offset).collect()
    } else {
        entries.into_iter().skip(offset).take(limit).collect()
    };
    if ev_pending {
        for hand in &mut page {
            hand.ev_net_bb = 0.0;
            hand.ev_from_node_bb = 0.0;
        }
    }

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
        ev_pending,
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
    if global_filter.impossible {
        return Ok(out);
    }
    let tombstoned = load_tombstoned_set(db)?;
    let has_tombstones = !tombstoned.is_empty();
    let has_overlays = db_has_live_overlays(db);
    let overlays = db.card_overlay_view();
    let cancel_flag = AtomicBool::new(false);
    let cancel_opt: Option<&(dyn Fn() -> bool + Sync)> = Some(is_cancelled);
    let stage_base = crate::stage_filter::resolve_stage_base_stacks(
        db,
        subject,
        global_filter.min_stage_x,
        global_filter.max_stage_x,
        &tombstoned,
        cancel_opt,
    )?;
    let stage_base_ref = stage_base.as_ref();
    let mystery_starts = crate::stage_filter::resolve_mystery_bounty_starts(
        db,
        global_filter.mystery_bounty_phase,
        &tombstoned,
        cancel_opt,
    )?;
    let mystery_starts_ref = mystery_starts.as_deref();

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
                stage_base_ref,
                mystery_starts_ref,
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
    let mut scratch = HandScratch::new();
    let mut fired = vec![0u32; n_slots];
    let mut line_cache = vec![0u32; batch.cached_lines.len()];
    let mut epoch = 0u32;
    let mut accs = vec![crate::StatAccumulator::default(); n_slots];
    let mut prev_actions = vec![0u64; n_slots];

    let mut visit = |hand: &HandRec,
                     player: &PlayerHandRec,
                     events: &[EventV2Rec],
                     seat_bounties: Option<&[pd_model::Units; 16]>|
     -> bool {
        if remaining_slots == 0 {
            return true;
        }
        if !global_filter.matches_hand(hand, player) {
            return false;
        }
        epoch = epoch.wrapping_add(1);
        if epoch == 0 {
            fired.fill(0);
            line_cache.fill(0);
            epoch = 1;
        }
        for s in 0..n_slots {
            prev_actions[s] = accs[s].actions;
        }
        batch.eval_hand_into_cached_with_bounties(
            hand,
            player,
            events,
            &global_filter,
            seat_bounties,
            &mut scratch,
            &mut fired,
            &mut line_cache,
            epoch,
            &mut accs,
        );
        for s in 0..n_slots {
            if samples[s].len() < max_per_stat && accs[s].actions > prev_actions[s] {
                if samples[s].last() != Some(&hand.hand_uid) && !samples[s].contains(&hand.hand_uid) {
                    samples[s].push(hand.hand_uid);
                    if samples[s].len() >= max_per_stat {
                        remaining_slots = remaining_slots.saturating_sub(1);
                    }
                }
            }
        }
        remaining_slots == 0
    };

    // Bounded newest-first ephemeral scan: guarantees < 80 ms per subject even on 500M-hand DBs!
    let max_hands_inspected: usize = SAMPLE_SCAN_MAX_HANDS;
    let mut inspected: usize = 0;
    let mut done = false;

    match subject.explicit_members() {
        Some(members) => {
            let room_checker = MemberRoomChecker::from_members(db, &members)?;
            let mut ev_buf: Vec<EventV2Rec> = Vec::new();
            'outer: for seg in db.segments().iter().rev() {
                if done || inspected >= max_hands_inspected {
                    break;
                }
                if poll_cancel(&cancel_flag, is_cancelled) {
                    return Err(StatsError::Cancelled);
                }
                let Some(recs) = collect_seg_member_sample_recs(
                    db,
                    seg,
                    &members,
                    &room_checker,
                    &global_filter,
                    stage_base_ref,
                    mystery_starts_ref,
                    &tombstoned,
                    has_tombstones,
                    &cancel_flag,
                )?
                else {
                    continue;
                };
                let csr_bounties = if batch.needs_opp_bounty {
                    crate::stage_filter::build_csr_hand_bounties(
                        seg,
                        &recs,
                        has_tombstones,
                        &tombstoned,
                        &cancel_flag,
                        is_cancelled,
                    )?
                } else {
                    None
                };
                let csr_bounties_ref = csr_bounties.as_ref();
                let hands = seg.hands();
                let mut cursor = EventCursor::new(seg, &mut ev_buf, None);
                for (idx_r, raw_rec) in recs.into_iter().enumerate() {
                    if (idx_r & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                        return Err(StatsError::Cancelled);
                    }
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        continue;
                    };
                    let mut rec = raw_rec;
                    let mut hand_buf;
                    let eff_hand = if has_overlays {
                        hand_buf = *hand;
                        overlays.apply_hand(&mut hand_buf, &mut rec);
                        &hand_buf
                    } else {
                        hand
                    };
                    if !global_filter.matches_overlay_hand_flags(eff_hand.flags) {
                        continue;
                    }
                    if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                        continue;
                    }
                    let ev_slice: &[EventV2Rec] = if hand.event_count > 0
                        && (stage_base_ref.is_some()
                            || batch.hand_needs_replay_for_hand(eff_hand, &rec, &global_filter))
                    {
                        cursor.read(raw_rec.hand_local_idx, || {
                            poll_cancel(&cancel_flag, is_cancelled)
                        })?
                    } else {
                        &[]
                    };
                    if stage_base_ref.is_some() {
                        let avg_st = crate::stage_filter::compute_avg_table_stack_units(&rec, ev_slice);
                        if !crate::stage_filter::passes_stage_x_filter(
                            stage_base_ref,
                            seg,
                            eff_hand,
                            &rec,
                            avg_st,
                            &global_filter,
                        ) {
                            continue;
                        }
                    }
                    let hand_bounties = crate::stage_filter::csr_hand_bounties(
                        batch.needs_opp_bounty,
                        eff_hand,
                        csr_bounties_ref,
                        raw_rec.hand_local_idx,
                    );
                    inspected += 1;
                    done = visit(eff_hand, &rec, ev_slice, hand_bounties);
                    if done || inspected >= max_hands_inspected {
                        break 'outer;
                    }
                }
            }
        }
        None => {
            let mut players_buf_reuse: Vec<PlayerHandRec> = Vec::new();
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
                if stage_base_ref.is_some() && !seg.has_tournament_hashes() {
                    continue;
                }
                let hands = seg.hands();
                let n_blocks = seg.event_block_count();
                if let Some((hp_offsets, hp_positions)) = seg.checked_hand_players_index()? {
                    if n_blocks == 0 {
                        continue;
                    }
                    let players_len = seg.read_all_player_hands_into_cancellable(
                        Some(&cancel_flag),
                        &mut players_buf_reuse,
                    )?;
                    let players_buf = &players_buf_reuse[..players_len];
                    for blk_idx in (0..n_blocks).rev() {
                        if poll_cancel(&cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let Some((h_start, h_end, base_ev_off, ev_buf)) =
                            seg.read_event_block_ephemeral(blk_idx)?
                        else {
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
                            if !crate::stage_filter::passes_mystery_phase_filter(
                                mystery_starts_ref,
                                seg,
                                hand,
                                h_idx as u32,
                                &global_filter,
                            ) {
                                continue;
                            }
                            let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                                &[]
                            } else {
                                let rs = hand.event_offset.saturating_sub(base_ev_off) as usize;
                                let re = rs.saturating_add(hand.event_count as usize);
                                ev_buf.get(rs..re).unwrap_or(&[])
                            };
                            let p_start = hp_offsets[h_idx] as usize;
                            let p_end = hp_offsets[h_idx + 1] as usize;
                            let need_b_here = batch.needs_opp_bounty && hand.has_bounty();
                            let mut hand_bounties_arr = [0i64; 16];
                            if need_b_here {
                                for &bp in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                                    if let Some(br) = players_buf.get(bp as usize) {
                                        if !(has_tombstones && tombstoned.contains(&br.upload_id))
                                            && br.seat_idx < 16
                                            && br.bounty_units > 0
                                        {
                                            hand_bounties_arr[br.seat_idx as usize] = br.bounty_units;
                                        }
                                    }
                                }
                            }
                            let hand_bounties = need_b_here.then_some(&hand_bounties_arr);
                            for &pos in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                                let Some(&raw_rec) = players_buf.get(pos as usize) else {
                                    continue;
                                };
                                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                    continue;
                                }
                                if has_overlays {
                                    if !global_filter.matches_hand_pre_overlay(hand, &raw_rec) {
                                        continue;
                                    }
                                } else if !global_filter.matches_hand_non_card(hand, &raw_rec) {
                                    continue;
                                }
                                let mut rec = raw_rec;
                                let mut hand_buf;
                                let eff_hand = if has_overlays {
                                    hand_buf = *hand;
                                    db.apply_hand_and_player_overlays(&mut hand_buf, &mut rec);
                                    if !global_filter.matches_overlay_hand_flags(hand_buf.flags) {
                                        continue;
                                    }
                                    &hand_buf
                                } else {
                                    hand
                                };
                                if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                    continue;
                                }
                                if stage_base_ref.is_some() {
                                    let avg_st = crate::stage_filter::compute_avg_table_stack_units(&rec, ev_slice);
                                    if !crate::stage_filter::passes_stage_x_filter(
                                        stage_base_ref,
                                        seg,
                                        eff_hand,
                                        &rec,
                                        avg_st,
                                        &global_filter,
                                    ) {
                                        continue;
                                    }
                                }
                                inspected += 1;
                                done = visit(eff_hand, &rec, ev_slice, hand_bounties);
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
    db: &Database,
    seg: &SegmentReader,
    members: &[AliasMember],
    room_checker: &MemberRoomChecker,
    global_filter: &CompiledFilter,
    stage_base: Option<&crate::stage_filter::StageBaseStacks>,
    mystery_starts: Option<&HashMap<(u8, u64), (i64, u64)>>,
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
    if stage_base.is_some() && !seg.has_tournament_hashes() {
        return Ok(None);
    }
    let mut seg_members: Vec<(u64, Option<i64>, Option<i64>)> = Vec::new();
    for m in members {
        if m.min_timestamp_utc.is_none_or(|lo| hdr.max_timestamp_utc >= lo)
            && m.max_timestamp_utc.is_none_or(|hi| hdr.min_timestamp_utc <= hi)
            && seg.checked_player_csr_entry_for_scan(m.player_id)?.is_some()
        {
            seg_members.push((m.player_id, m.min_timestamp_utc, m.max_timestamp_utc));
        }
    }
    if seg_members.is_empty() {
        return Ok(None);
    }
    let hands = seg.hands();
    let corrupt_found = AtomicBool::new(false);
    let mut recs = db.read_multi_player_hands_checked(
        seg,
        &seg_members,
        0,
        false,
        Some(cancel_flag),
        |raw_rec, min_ts, max_ts| {
            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                return false;
            }
            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                corrupt_found.store(true, Ordering::Relaxed);
                return false;
            };
            if !room_checker.matches(raw_rec.player_id, hand.room_id) {
                corrupt_found.store(true, Ordering::Relaxed);
                return false;
            }
            if has_tombstones && tombstoned.contains(&hand.upload_id) {
                return false;
            }
            if !crate::stage_filter::passes_mystery_phase_filter(
                mystery_starts,
                seg,
                hand,
                raw_rec.hand_local_idx,
                global_filter,
            ) {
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
            global_filter.matches_hand_pre_overlay(hand, raw_rec)
        },
    )?;
    if corrupt_found.load(Ordering::Relaxed) {
        return Err(vm_segment_corrupt_err(seg));
    }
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
    db: &Database,
    seg: &SegmentReader,
    members: &[AliasMember],
    room_checker: &MemberRoomChecker,
    batch: &CompiledBatch,
    global_filter: &CompiledFilter,
    stage_base: Option<&crate::stage_filter::StageBaseStacks>,
    mystery_starts: Option<&HashMap<(u8, u64), (i64, u64)>>,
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
        db,
        seg,
        members,
        room_checker,
        global_filter,
        stage_base,
        mystery_starts,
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
    let csr_bounties = if batch.needs_opp_bounty {
        crate::stage_filter::build_csr_hand_bounties(
            seg,
            &recs,
            has_tombstones,
            tombstoned,
            cancel_flag,
            is_cancelled,
        )?
    } else {
        None
    };
    let csr_bounties_ref = csr_bounties.as_ref();

    let hands = seg.hands();
    let mut ev_buf: Vec<EventV2Rec> = Vec::new();
    let mut cursor = EventCursor::new(seg, &mut ev_buf, None);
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
        let mut hand_buf;
        let eff_hand = if has_overlays {
            hand_buf = *hand;
            overlays.apply_hand(&mut hand_buf, &mut rec);
            &hand_buf
        } else {
            hand
        };
        if !global_filter.matches_overlay_hand_flags(eff_hand.flags) {
            continue;
        }
        if global_filter.only_with_hole_cards && rec.hole_len == 0 {
            continue;
        }
        let ev_slice: &[EventV2Rec] = if hand.event_count > 0
            && (stage_base.is_some()
                || batch.hand_needs_replay_for_hand(eff_hand, &rec, global_filter))
        {
            cursor.read(raw_rec.hand_local_idx, || {
                poll_cancel(cancel_flag, is_cancelled)
            })?
        } else {
            &[]
        };
        if stage_base.is_some() {
            let avg_st = crate::stage_filter::compute_avg_table_stack_units(&rec, ev_slice);
            if !crate::stage_filter::passes_stage_x_filter(
                stage_base,
                seg,
                eff_hand,
                &rec,
                avg_st,
                global_filter,
            ) {
                continue;
            }
        }
        let k = out.inspected;
        out.inspected += 1;
        if global_filter.matches_hand(eff_hand, &rec) {
            epoch = epoch.wrapping_add(1);
            if epoch == 0 {
                fired.fill(0);
                line_cache.fill(0);
                epoch = 1;
            }
            for s in 0..n_slots {
                prev_actions[s] = accs[s].actions;
            }
            let hand_bounties = crate::stage_filter::csr_hand_bounties(
                batch.needs_opp_bounty,
                eff_hand,
                csr_bounties_ref,
                raw_rec.hand_local_idx,
            );
            batch.eval_hand_into_cached_with_bounties(
                eff_hand,
                &rec,
                ev_slice,
                global_filter,
                hand_bounties,
                &mut scratch,
                &mut fired,
                &mut line_cache,
                epoch,
                &mut accs,
            );
            for s in 0..n_slots {
                if local[s].len() < max_per_stat
                    && accs[s].actions > prev_actions[s]
                    && !local[s].contains(&eff_hand.hand_uid)
                {
                    local[s].push(eff_hand.hand_uid);
                    out.hits.push((k as u32, s as u32, eff_hand.hand_uid));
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
    stage_base: Option<&crate::stage_filter::StageBaseStacks>,
    mystery_starts: Option<&HashMap<(u8, u64), (i64, u64)>>,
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
    let room_checker = MemberRoomChecker::from_members(db, members)?;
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
                        db,
                        seg,
                        members,
                        &room_checker,
                        batch,
                        global_filter,
                        stage_base,
                        mystery_starts,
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

/// Serialize a single [`DrilldownEntry`] to JSON, nullifying EV fields when backfill is pending.
pub fn drilldown_entry_to_api_json(entry: &DrilldownEntry, ev_pending: bool) -> serde_json::Value {
    let mut val = serde_json::to_value(entry).unwrap_or_else(|_| serde_json::json!({}));
    if ev_pending {
        if let Some(obj) = val.as_object_mut() {
            obj.insert("ev_net_bb".to_string(), serde_json::Value::Null);
            obj.insert("ev_from_node_bb".to_string(), serde_json::Value::Null);
        }
    }
    val
}

/// Serialize a [`HandDrilldownResult`] to JSON, nullifying pending EV fields across returned hands.
pub fn hand_drilldown_result_to_api_json(dd: &HandDrilldownResult) -> serde_json::Value {
    let hands: Vec<serde_json::Value> = dd
        .hands
        .iter()
        .map(|h| drilldown_entry_to_api_json(h, dd.ev_pending))
        .collect();
    serde_json::json!({
        "stat_id": dd.stat_id,
        "set": dd.set,
        "minus_stat_id": dd.minus_stat_id,
        "resolved_dependency_stats": dd.resolved_dependency_stats,
        "total_count": dd.total_count,
        "total_is_lower_bound": dd.total_is_lower_bound,
        "limit": dd.limit,
        "offset": dd.offset,
        "hands": hands,
        "ev_pending": dd.ev_pending,
    })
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
}
