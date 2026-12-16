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
use pd_stats::{QueryFilter, Subject};
use pd_storage::{Database, SegmentReader};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

#[inline]
fn ordered_pair(a: u64, b: u64) -> (u64, u64) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

const PID_BITSET_MAX_ID: u64 = 4_000_000;

enum PidFilter<'a> {
    Bitset { words: Vec<u64>, max_pid: u64 },
    Set(&'a HashSet<u64>),
}

impl<'a> PidFilter<'a> {
    fn build(ids: &[u64], set: &'a HashSet<u64>) -> Self {
        let max_pid = ids.iter().copied().max().unwrap_or(0);
        if max_pid <= PID_BITSET_MAX_ID {
            let word_len = (max_pid as usize / 64) + 1;
            let mut words = vec![0u64; word_len];
            for &pid in ids {
                words[(pid as usize) >> 6] |= 1u64 << (pid & 63);
            }
            Self::Bitset { words, max_pid }
        } else {
            Self::Set(set)
        }
    }

    #[inline]
    fn contains(&self, pid: u64) -> bool {
        match self {
            Self::Bitset { words, max_pid } => {
                pid <= *max_pid && (words[(pid as usize) >> 6] & (1u64 << (pid & 63))) != 0
            }
            Self::Set(s) => s.contains(&pid),
        }
    }
}

fn resolve_name(db: &Database, pid: u64) -> String {
    db.player_name(pid)
        .map(|(_, n)| n.to_string())
        .unwrap_or_else(|| format!("player_{pid}"))
}

#[inline]
fn matches_decision_stacks_for_rec(
    seg: &pd_storage::SegmentReader,
    hand: &HandRec,
    rec: &PlayerHandRec,
    compiled: &pd_stats::query::CompiledFilter,
) -> Result<bool> {
    if !compiled.has_decision_stack_filter() {
        return Ok(true);
    }
    Ok(seg.try_with_hand_events(hand, |evs| {
        pd_stats::hand_matches_decision_stacks(hand, rec, evs, compiled)
    })?)
}

/// Ephemeral zero-OnceLock collector for up to `limit` live `hand_uid`s belonging to `player_id`.
/// Decompresses zero event blocks and leaves zero permanent cache RAM behind.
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
        let Ok(recs) = db.read_player_hands_checked(seg, player_id) else {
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

#[derive(Default)]
struct CoseatSegmentAcc {
    total_hands: u64,
    stratum_hands: HashMap<Stratum, u64>,
    stratum_seat_slots: HashMap<Stratum, u64>,
    player_stratum: HashMap<(u64, Stratum), u64>,
    player_totals: HashMap<u64, u64>,
    pair_counts: HashMap<(u64, u64), u64>,
    pair_evidence: HashMap<(u64, u64), Vec<u64>>,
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
    let has_player_filter =
        compiled.has_player_level_filters() || compiled.has_decision_stack_filter();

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
    let focus_filter: Option<PidFilter<'_>> = match (focus_ids.as_ref(), focus_set.as_ref()) {
        (Some(ids), Some(set)) => Some(PidFilter::build(ids, set)),
        _ => None,
    };

    let candidate_segs: Vec<&SegmentReader> = db
        .segments()
        .iter()
        .filter(|seg| {
            let hdr = seg.header();
            if hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
                return false;
            }
            compiled.segment_may_match(hdr)
        })
        .collect();

    let seg_accs: Vec<CoseatSegmentAcc> = antifraud_pool().install(|| {
        candidate_segs
            .par_iter()
            .map(|seg| -> Result<CoseatSegmentAcc> {
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let mut acc = CoseatSegmentAcc::default();
                let hands = seg.hands();
                if hands.is_empty() {
                    return Ok(acc);
                }

                // Fast focused paths when no player-level filter is active:
                // 1) Stratum totals straight from mmap `hands.bin` (0 decompression!)
                // 2) Ephemeral per-player CSR reads ONLY for `target_id` or `focus_ids`!
                if !has_player_filter && (target_id.is_some() || focus_ids.is_some()) {
                    for (h_loop_idx, hand) in hands.iter().enumerate() {
                        if (h_loop_idx & 0xFF) == 0 && is_cancelled() {
                            return Err(AntiFraudError::Stats(
                                pd_stats::StatsError::Cancelled,
                            ));
                        }
                        if db.is_upload_tombstoned(hand.upload_id) {
                            continue;
                        }
                        if hand.n_players < 2 {
                            continue;
                        }
                        if cfg.hu_only && hand.n_players != 2 {
                            continue;
                        }
                        if !compiled.matches_hand_header(hand) {
                            continue;
                        }
                        acc.total_hands += 1;
                        let stratum: Stratum = (hand.room_id, hand.format, hand.bb_units);
                        *acc.stratum_hands.entry(stratum).or_insert(0) += 1;
                        *acc.stratum_seat_slots.entry(stratum).or_insert(0) +=
                            hand.n_players as u64;
                    }

                    if let Some(tid) = target_id {
                        if seg.player_csr_entry(tid).is_none() {
                            return Ok(acc);
                        }
                        let recs = db.read_player_hands_checked(seg, tid)?;
                        let mut tid_h_idxs: Vec<u32> = Vec::with_capacity(recs.len());
                        for (rec_idx, rec) in recs.into_iter().enumerate() {
                            if (rec_idx & 0xFF) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            if db.is_upload_tombstoned(rec.upload_id) {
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
                            tid_h_idxs.push(rec.hand_local_idx);
                        }
                        tid_h_idxs.sort_unstable();
                        tid_h_idxs.dedup();

                        let mut hp_blk_cache: HashMap<(u32, usize), Vec<PlayerHandRec>> =
                            HashMap::new();
                        let mut opp_pids: Vec<u64> = Vec::with_capacity(10);
                        for (idx_pos, &h_idx) in tid_h_idxs.iter().enumerate() {
                            if (idx_pos & 0xFF) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            let hand = &hands[h_idx as usize];
                            let stratum: Stratum = (hand.room_id, hand.format, hand.bb_units);
                            if !compiled.matches_hand_header(hand) {
                                continue;
                            }

                            let all_seats = seg.try_hand_players_ephemeral_cached(h_idx, &mut hp_blk_cache)?;
                            let Some(tid_rec) = all_seats.iter().find(|p| {
                                !db.is_upload_tombstoned(p.upload_id) && p.player_id == tid
                            }) else {
                                continue;
                            };
                            if !compiled.matches_hand(hand, tid_rec) {
                                continue;
                            }
                            *acc.player_totals.entry(tid).or_insert(0) += 1;
                            *acc.player_stratum.entry((tid, stratum)).or_insert(0) += 1;

                            opp_pids.clear();
                            for p in &all_seats {
                                if db.is_upload_tombstoned(p.upload_id)
                                    || p.player_id == tid
                                    || !compiled.matches_hand(hand, p)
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
                                let key = ordered_pair(tid, opp);
                                *acc.pair_counts.entry(key).or_insert(0) += 1;
                                if cfg.max_evidence_hands > 0 {
                                    let ev = acc.pair_evidence.entry(key).or_default();
                                    if ev.len() < cfg.max_evidence_hands {
                                        ev.push(hand.hand_uid);
                                    }
                                }
                            }
                        }
                        return Ok(acc);
                    }

                    let f_ids = focus_ids.as_ref().unwrap();
                    let f_filter = focus_filter.as_ref().unwrap();
                    let present_ids: Vec<u64> = f_ids
                        .iter()
                        .copied()
                        .filter(|&pid| seg.player_csr_entry(pid).is_some())
                        .collect();
                    if present_ids.is_empty() {
                        return Ok(acc);
                    }
                    let mut focus_entries: Vec<(u32, u64)> = Vec::new();
                    if present_ids.len() < 16 {
                        for pid in present_ids {
                            if is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            let recs = db.read_player_hands_checked(seg, pid)?;
                            for (rec_idx, rec) in recs.into_iter().enumerate() {
                                if (rec_idx & 0xFF) == 0 && is_cancelled() {
                                    return Err(AntiFraudError::Stats(
                                        pd_stats::StatsError::Cancelled,
                                    ));
                                }
                                if db.is_upload_tombstoned(rec.upload_id) {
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
                                focus_entries.push((rec.hand_local_idx, pid));
                            }
                        }
                    } else {
                        db.validate_segment_all_player_rooms_and_recs(seg)?;
                        let local_cancel = std::sync::atomic::AtomicBool::new(false);
                        let scan_res = seg.for_each_player_block_serial_cancellable(
                            Some(&local_cancel),
                            |blk| {
                                if is_cancelled() {
                                    local_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                                    return;
                                }
                                for rec in blk {
                                    if !f_filter.contains(rec.player_id) {
                                        continue;
                                    }
                                    if db.is_upload_tombstoned(rec.upload_id) {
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
                        match scan_res {
                            Ok(()) => {
                                if is_cancelled()
                                    || local_cancel.load(std::sync::atomic::Ordering::Relaxed)
                                {
                                    return Err(AntiFraudError::Stats(
                                        pd_stats::StatsError::Cancelled,
                                    ));
                                }
                            }
                            Err(pd_storage::StorageError::Cancelled) => {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            Err(e) => return Err(e.into()),
                        }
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
                let hp_idx = seg.checked_hand_players_index()?;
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
                    if !compiled.matches_hand_header(hand) {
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

                    let stratum: Stratum = (hand.room_id, hand.format, hand.bb_units);
                    let mut matched_slots = 0u64;
                    hand_pids.clear();
                    for &pos in pos_slice {
                        let Some(p) = all_ph.get(pos as usize) else {
                            continue;
                        };
                        if db.is_upload_tombstoned(p.upload_id) {
                            continue;
                        }
                        if !compiled.matches_hand(hand, p)
                            || !matches_decision_stacks_for_rec(seg, hand, p, &compiled)?
                        {
                            continue;
                        }
                        matched_slots += 1;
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
                    if matched_slots == 0 {
                        continue;
                    }
                    acc.total_hands += 1;
                    *acc.stratum_hands.entry(stratum).or_insert(0) += 1;
                    *acc.stratum_seat_slots.entry(stratum).or_insert(0) += matched_slots;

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

    let mut total_hands = 0u64;
    let mut stratum_hands: HashMap<Stratum, u64> = HashMap::new();
    let mut stratum_seat_slots: HashMap<Stratum, u64> = HashMap::new();
    let mut player_stratum: HashMap<(u64, Stratum), u64> = HashMap::new();
    let mut player_totals: HashMap<u64, u64> = HashMap::new();
    let mut pair_counts: HashMap<(u64, u64), u64> = HashMap::new();
    let mut pair_evidence: HashMap<(u64, u64), Vec<u64>> = HashMap::new();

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
        if cfg.max_evidence_hands > 0 {
            for (k, evs) in part.pair_evidence {
                let dst = pair_evidence.entry(k).or_default();
                if dst.len() < cfg.max_evidence_hands {
                    let rem = cfg.max_evidence_hands - dst.len();
                    dst.extend(evs.into_iter().take(rem));
                }
            }
        }
    }

    // Pass 2 (1-vs-DB CSR path): compute full DB totals & strata strictly for qualifying opponents of `target_id`.
    if !has_player_filter {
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
                let opp_set: HashSet<u64> = qualifying_opps.iter().copied().collect();
                let opp_filter = PidFilter::build(&qualifying_opps, &opp_set);
                let opp_parts: Vec<(HashMap<u64, u64>, HashMap<(u64, Stratum), u64>)> =
                    antifraud_pool().install(|| {
                        candidate_segs
                            .par_iter()
                            .map(|seg| -> Result<(HashMap<u64, u64>, HashMap<(u64, Stratum), u64>)> {
                                if is_cancelled() {
                                    return Err(AntiFraudError::Stats(
                                        pd_stats::StatsError::Cancelled,
                                    ));
                                }
                                let hands = seg.hands();
                                let mut pt: HashMap<u64, u64> = HashMap::new();
                                let mut ps: HashMap<(u64, Stratum), u64> = HashMap::new();
                                if hands.is_empty() {
                                    return Ok((pt, ps));
                                }
                                let present_opps: Vec<u64> = qualifying_opps
                                    .iter()
                                    .copied()
                                    .filter(|&opp| seg.player_csr_entry(opp).is_some())
                                    .collect();
                                if present_opps.is_empty() {
                                    return Ok((pt, ps));
                                }
                                if present_opps.len() < 16 {
                                    let mut opp_h: Vec<u32> = Vec::new();
                                    for opp in present_opps {
                                        if is_cancelled() {
                                            return Err(AntiFraudError::Stats(
                                                pd_stats::StatsError::Cancelled,
                                            ));
                                        }
                                        opp_h.clear();
                                        let recs = db.read_player_hands_checked(seg, opp)?;
                                        for (r_idx, rec) in recs.into_iter().enumerate() {
                                            if (r_idx & 0xFF) == 0 && is_cancelled() {
                                                return Err(AntiFraudError::Stats(
                                                    pd_stats::StatsError::Cancelled,
                                                ));
                                            }
                                            if db.is_upload_tombstoned(rec.upload_id) {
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
                                            opp_h.push(rec.hand_local_idx);
                                        }
                                        opp_h.sort_unstable();
                                        opp_h.dedup();
                                        for &h_idx in &opp_h {
                                            let hand = &hands[h_idx as usize];
                                            let stratum: Stratum =
                                                (hand.room_id, hand.format, hand.bb_units);
                                            *pt.entry(opp).or_insert(0) += 1;
                                            *ps.entry((opp, stratum)).or_insert(0) += 1;
                                        }
                                    }
                                } else {
                                    db.validate_segment_all_player_rooms_and_recs(seg)?;
                                    let local_cancel = std::sync::atomic::AtomicBool::new(false);
                                    let mut opp_entries: Vec<(u64, u32)> = Vec::new();
                                    let scan_res = seg.for_each_player_block_serial_cancellable(
                                        Some(&local_cancel),
                                        |blk| {
                                            if is_cancelled() {
                                                local_cancel.store(
                                                    true,
                                                    std::sync::atomic::Ordering::Relaxed,
                                                );
                                                return;
                                            }
                                            for rec in blk {
                                                if !opp_filter.contains(rec.player_id) {
                                                    continue;
                                                }
                                                if db.is_upload_tombstoned(rec.upload_id) {
                                                    continue;
                                                }
                                                let Some(hand) = hands.get(rec.hand_local_idx as usize)
                                                else {
                                                    continue;
                                                };
                                                if db.is_upload_tombstoned(hand.upload_id)
                                                    || hand.n_players < 2
                                                    || (cfg.hu_only && hand.n_players != 2)
                                                    || !compiled.matches_hand_header(hand)
                                                {
                                                    continue;
                                                }
                                                opp_entries.push((rec.player_id, rec.hand_local_idx));
                                            }
                                        },
                                    );
                                    match scan_res {
                                        Ok(()) => {
                                            if is_cancelled()
                                                || local_cancel
                                                    .load(std::sync::atomic::Ordering::Relaxed)
                                            {
                                                return Err(AntiFraudError::Stats(
                                                    pd_stats::StatsError::Cancelled,
                                                ));
                                            }
                                        }
                                        Err(pd_storage::StorageError::Cancelled) => {
                                            return Err(AntiFraudError::Stats(
                                                pd_stats::StatsError::Cancelled,
                                            ));
                                        }
                                        Err(e) => return Err(e.into()),
                                    }
                                    opp_entries.sort_unstable();
                                    opp_entries.dedup();
                                    for (opp, h_idx) in opp_entries {
                                        let hand = &hands[h_idx as usize];
                                        let stratum: Stratum =
                                            (hand.room_id, hand.format, hand.bb_units);
                                        *pt.entry(opp).or_insert(0) += 1;
                                        *ps.entry((opp, stratum)).or_insert(0) += 1;
                                    }
                                }
                                Ok((pt, ps))
                            })
                            .collect::<Result<Vec<_>>>()
                    })?;
                for (pt, ps) in opp_parts {
                    for (k, v) in pt {
                        *player_totals.entry(k).or_insert(0) += v;
                    }
                    for (k, v) in ps {
                        *player_stratum.entry(k).or_insert(0) += v;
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
        b.shared_hands.cmp(&a.shared_hands).then_with(|| {
            b.ratio_o_over_e
                .unwrap_or(0.0)
                .total_cmp(&a.ratio_o_over_e.unwrap_or(0.0))
        })
    });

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
        total_pairs_seen: pair_counts.len(),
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
    let players = crate::list_all_players_paginated(db, cfg.room_filter)?;
    let mut eligible_ids: Vec<u64> = Vec::with_capacity(players.len());
    for p in players {
        if db.try_player_hand_count(p.player_id)? >= cfg.min_hands {
            eligible_ids.push(p.player_id);
        }
    }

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
    for (old_i, new_i, old_first, old_last, new_first, new_last, gap_secs, sim, avail, component_scores) in
        matched_pairs
    {
        let old = &fps[old_i];
        let new = &fps[new_i];
        sims.push(sim);
        let ev_old = collect_player_sample_uids_ephemeral(db, old.player_id, 5);
        let ev_new = collect_player_sample_uids_ephemeral(db, new.player_id, 5);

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
    /// Include all evaluated H2H pairs meeting `min_shared_hands`/`min_h2h_pots` even below `min_chipdump_z`.
    #[serde(default)]
    pub include_all_h2h_pairs: bool,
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
            include_all_h2h_pairs: false,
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
    #[serde(default)]
    pub constant_transfer: bool,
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

    let candidate_segs: Vec<&SegmentReader> = db
        .segments()
        .iter()
        .filter(|seg| {
            let hdr = seg.header();
            if hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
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
                let is_v2 = seg.is_v2();
                if !is_v2 {
                    seg.ensure_events_binding_valid()?;
                }

                // 1-vs-DB CSR fast path: scan ONLY segments & hands where `target_id` is seated.
                if let Some(tid) = target_id {
                    if seg.player_csr_entry(tid).is_none() {
                        return Ok(acc);
                    }
                    let recs = db.read_player_hands_checked(seg, tid)?;
                    let mut tid_recs: Vec<PlayerHandRec> = Vec::with_capacity(recs.len());
                    for (rec_idx, rec) in recs.into_iter().enumerate() {
                        if (rec_idx & 0xFF) == 0 && is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        if db.is_upload_tombstoned(rec.upload_id) {
                            continue;
                        }
                        let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                            continue;
                        };
                        if db.is_upload_tombstoned(hand.upload_id) || hand.n_players < 2 {
                            continue;
                        }
                        if !compiled.matches_hand(hand, &rec)
                            || !matches_decision_stacks_for_rec(seg, hand, &rec, &compiled)?
                        {
                            continue;
                        }
                        tid_recs.push(rec);
                    }
                    if tid_recs.is_empty() {
                        return Ok(acc);
                    }
                    tid_recs.sort_unstable_by_key(|r| r.hand_local_idx);
                    tid_recs.dedup_by_key(|r| r.hand_local_idx);

                    let mut hp_blk_cache: HashMap<(u32, usize), Vec<PlayerHandRec>> = HashMap::new();
                    let mut cur_ev_blk: Option<(usize, u64, Vec<EventV2Rec>)> = None;
                    let mut seats_buf: Vec<PlayerHandRec> = Vec::with_capacity(10);
                    let mut opp_pids: Vec<u64> = Vec::with_capacity(10);

                    for (idx_pos, tid_rec) in tid_recs.iter().enumerate() {
                        if (idx_pos & 0xFF) == 0 && is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        let h_idx = tid_rec.hand_local_idx;
                        let hand = &hands[h_idx as usize];
                        seats_buf.clear();
                        opp_pids.clear();
                        for p in seg.try_hand_players_ephemeral_cached(h_idx, &mut hp_blk_cache)? {
                            if db.is_upload_tombstoned(p.upload_id) {
                                continue;
                            }
                            seats_buf.push(p);
                            if p.player_id != tid
                                && focus_set.as_ref().is_none_or(|fset| fset.contains(&p.player_id))
                                && compiled.matches_hand(hand, &p)
                                && matches_decision_stacks_for_rec(seg, hand, &p, &compiled)?
                            {
                                opp_pids.push(p.player_id);
                            }
                        }
                        if seats_buf.len() < 2 {
                            continue;
                        }
                        acc.hands_scanned += 1;

                        let any_saw_flop = seats_buf
                            .iter()
                            .any(|p| (p.preflop_flags & pf_flags::SAW_FLOP) != 0);

                        let (post_bet_or_raise_seen, seat_post_aggr, seat_post_decs) =
                            if any_saw_flop && hand.event_count > 0 {
                                let ev_slice: &[EventV2Rec] = if !is_v2 {
                                    seg.try_hand_events_v1(hand)?
                                } else {
                                    let b_idx = seg.event_block_for_hand_idx(h_idx);
                                    if cur_ev_blk.as_ref().is_none_or(|(b, _, _)| *b != b_idx) {
                                        cur_ev_blk = seg
                                            .read_event_block_ephemeral(b_idx)?
                                            .map(|(_, _, base_off, buf)| (b_idx, base_off, buf));
                                    }
                                    if let Some((_, base_off, ref buf)) = cur_ev_blk {
                                        let s_off =
                                            hand.event_offset.saturating_sub(base_off) as usize;
                                        let e_off = s_off.saturating_add(hand.event_count as usize);
                                        buf.get(s_off..e_off).unwrap_or(&[])
                                    } else {
                                        &[]
                                    }
                                };
                                count_postflop_events(ev_slice)
                            } else {
                                (false, [0u64; 16], [0u64; 16])
                            };

                        if any_saw_flop {
                            for p in &seats_buf {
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

                        opp_pids.sort_unstable();
                        opp_pids.dedup();
                        for &opp in &opp_pids {
                            acc.pair_acc
                                .entry(ordered_pair(tid, opp))
                                .or_default()
                                .shared_hands += 1;
                        }

                        if let Some((p1, p2)) = identify_h2h_pair(hand, &seats_buf) {
                            let involves_tid = p1.player_id == tid || p2.player_id == tid;
                            if involves_tid && p1.player_id != p2.player_id {
                                let opp = if p1.player_id == tid {
                                    p2.player_id
                                } else {
                                    p1.player_id
                                };
                                if opp_pids.binary_search(&opp).is_ok() {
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
                // read ONLY focus players' CSR slices, and decompress ONLY event blocks where
                // a focus player saw a flop (zero OnceLock RAM retention!).
                if let Some(ref f_ids) = focus_ids {
                    let fset = focus_set.as_ref().unwrap();
                    let mut focus_recs: Vec<PlayerHandRec> = Vec::new();
                    for &pid in f_ids {
                        if is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        if seg.player_csr_entry(pid).is_none() {
                            continue;
                        }
                        let recs = db.read_player_hands_checked(seg, pid)?;
                        for (rec_idx, rec) in recs.into_iter().enumerate() {
                            if (rec_idx & 0xFF) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            if db.is_upload_tombstoned(rec.upload_id) {
                                continue;
                            }
                            let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                continue;
                            };
                            if db.is_upload_tombstoned(hand.upload_id) || hand.n_players < 2 {
                                continue;
                            }
                            if !compiled.matches_hand(hand, &rec)
                                || !matches_decision_stacks_for_rec(seg, hand, &rec, &compiled)?
                            {
                                continue;
                            }
                            focus_recs.push(rec);
                        }
                    }
                    if focus_recs.is_empty() {
                        return Ok(acc);
                    }
                    focus_recs.sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));

                    // Count multiway candidate hands where >= 2 focus players entered pot at a 3+ player table.
                    // If > 16 such hands in this segment, decode `all_ph` once instead of per-hand ephemeral lookup.
                    let mut multiway_check_needed = 0usize;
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
                                        multiway_check_needed += 1;
                                    }
                                }
                            }
                        }
                    }
                    let all_ph_opt: Option<Vec<PlayerHandRec>> = if multiway_check_needed > 16 {
                        Some(seg.read_all_player_hands_ephemeral()?)
                    } else {
                        None
                    };
                    let hp_idx = seg.checked_hand_players_index()?;
                    let fallback_groups = if all_ph_opt.is_some() && hp_idx.is_none() {
                        Some(build_hand_groups_fallback(
                            hands.len(),
                            all_ph_opt.as_ref().unwrap(),
                        ))
                    } else {
                        None
                    };

                    let mut cur_ev_blk: Option<(usize, u64, Vec<EventV2Rec>)> = None;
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
                                let ev_slice: &[EventV2Rec] = if !is_v2 {
                                    seg.try_hand_events_v1(hand)?
                                } else {
                                    let b_idx = seg.event_block_for_hand_idx(h_idx);
                                    if cur_ev_blk.as_ref().is_none_or(|(b, _, _)| *b != b_idx) {
                                        cur_ev_blk = seg
                                            .read_event_block_ephemeral(b_idx)?
                                            .map(|(_, _, base_off, buf)| (b_idx, base_off, buf));
                                    }
                                    if let Some((_, base_off, ref buf)) = cur_ev_blk {
                                        let s_off =
                                            hand.event_offset.saturating_sub(base_off) as usize;
                                        let e_off = s_off.saturating_add(hand.event_count as usize);
                                        buf.get(s_off..e_off).unwrap_or(&[])
                                    } else {
                                        &[]
                                    }
                                };
                                count_postflop_events(ev_slice)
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
                                full_seats_buf.clear();
                                if let Some(ref all_ph) = all_ph_opt {
                                    let pos_slice: &[u32] = if let Some((offsets, positions)) = hp_idx
                                    {
                                        let s = offsets[h_idx as usize] as usize;
                                        let e = offsets[h_idx as usize + 1] as usize;
                                        positions.get(s..e).unwrap_or(&[])
                                    } else {
                                        fallback_groups
                                            .as_ref()
                                            .and_then(|g| g.get(h_idx as usize))
                                            .map(Vec::as_slice)
                                            .unwrap_or(&[])
                                    };
                                    for &pos in pos_slice {
                                        if let Some(&r) = all_ph.get(pos as usize) {
                                            full_seats_buf.push(r);
                                        }
                                    }
                                } else {
                                    full_seats_buf = seg.try_hand_players_ephemeral(h_idx)?;
                                }
                                identify_h2h_pair(hand, &full_seats_buf)
                                    .filter(|(p1, p2)| {
                                        let _ = fset;
                                        grp.iter().any(|g| g.player_id == p1.player_id && g.seat_idx == p1.seat_idx)
                                            && grp.iter().any(|g| g.player_id == p2.player_id && g.seat_idx == p2.seat_idx)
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

                // Full-DB ephemeral scan: decode `player_hands.zst` ONCE per segment + each 256-hand
                // event block AT MOST ONCE (only if a hand in the block saw a flop). 0 OnceLock RAM!
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let all_ph = seg.read_all_player_hands_ephemeral()?;
                let hp_idx = seg.checked_hand_players_index()?;
                let fallback_groups = if hp_idx.is_none() {
                    Some(build_hand_groups_fallback(hands.len(), &all_ph))
                } else {
                    None
                };

                let mut cur_ev_blk: Option<(usize, u64, Vec<EventV2Rec>)> = None;
                let mut seats_buf: Vec<PlayerHandRec> = Vec::with_capacity(10);
                let mut matched_seats: Vec<PlayerHandRec> = Vec::with_capacity(10);

                for (local_idx, hand) in hands.iter().enumerate() {
                    if (local_idx & 0xFF) == 0 && is_cancelled() {
                        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                    }
                    if db.is_upload_tombstoned(hand.upload_id) {
                        continue;
                    }
                    if !compiled.matches_hand_header(hand) {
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
                    matched_seats.clear();
                    for &pos in pos_slice {
                        if let Some(&r) = all_ph.get(pos as usize) {
                            if db.is_upload_tombstoned(r.upload_id) {
                                continue;
                            }
                            seats_buf.push(r);
                            if compiled.matches_hand(hand, &r)
                                && matches_decision_stacks_for_rec(seg, hand, &r, &compiled)?
                            {
                                matched_seats.push(r);
                            }
                        }
                    }
                    if seats_buf.len() < 2 || matched_seats.is_empty() {
                        continue;
                    }
                    acc.hands_scanned += 1;

                    let any_saw_flop = matched_seats
                        .iter()
                        .any(|p| (p.preflop_flags & pf_flags::SAW_FLOP) != 0);

                    let (post_bet_or_raise_seen, seat_post_aggr, seat_post_decs) =
                        if any_saw_flop && hand.event_count > 0 {
                            let ev_slice: &[EventV2Rec] = if !is_v2 {
                                seg.try_hand_events_v1(hand)?
                            } else {
                                let b_idx = seg.event_block_for_hand_idx(local_idx as u32);
                                if cur_ev_blk.as_ref().is_none_or(|(b, _, _)| *b != b_idx) {
                                    cur_ev_blk = seg
                                        .read_event_block_ephemeral(b_idx)?
                                        .map(|(_, _, base_off, buf)| (b_idx, base_off, buf));
                                }
                                if let Some((_, base_off, ref buf)) = cur_ev_blk {
                                    let s_off =
                                        hand.event_offset.saturating_sub(base_off) as usize;
                                    let e_off = s_off.saturating_add(hand.event_count as usize);
                                    buf.get(s_off..e_off).unwrap_or(&[])
                                } else {
                                    &[]
                                }
                            };
                            count_postflop_events(ev_slice)
                        } else {
                            (false, [0u64; 16], [0u64; 16])
                        };

                    if any_saw_flop {
                        for p in &matched_seats {
                            let s = p.seat_idx as usize;
                            if s < 16 && seat_post_decs[s] > 0 {
                                let b = acc.base_post.entry(p.player_id).or_default();
                                b.post_aggr += seat_post_aggr[s];
                                b.post_decs += seat_post_decs[s];
                            }
                        }
                    }

                    for a in 0..matched_seats.len() {
                        for b in (a + 1)..matched_seats.len() {
                            let pa = matched_seats[a].player_id;
                            let pb = matched_seats[b].player_id;
                            if pa != pb {
                                acc.pair_acc
                                    .entry(ordered_pair(pa, pb))
                                    .or_default()
                                    .shared_hands += 1;
                            }
                        }
                    }

                    if let Some((p1, p2)) = identify_h2h_pair(hand, &seats_buf) {
                        let p1_ok = matched_seats
                            .iter()
                            .any(|m| m.player_id == p1.player_id && m.seat_idx == p1.seat_idx);
                        let p2_ok = matched_seats
                            .iter()
                            .any(|m| m.player_id == p2.player_id && m.seat_idx == p2.seat_idx);
                        if p1_ok && p2_ok {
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
                        let is_v2 = seg.is_v2();
                        if !is_v2 {
                            seg.ensure_events_binding_valid()?;
                        }
                        let mut cur_ev_blk: Option<(usize, u64, Vec<EventV2Rec>)> = None;
                        let mut opp_recs: Vec<(u32, u8)> = Vec::new();
                        for &opp in &qualifying_opps {
                            if is_cancelled() {
                                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                            }
                            if seg.player_csr_entry(opp).is_none() {
                                continue;
                            }
                            opp_recs.clear();
                            let recs = db.read_player_hands_checked(seg, opp)?;
                            for (r_idx, rec) in recs.into_iter().enumerate() {
                                if (r_idx & 0xFF) == 0 && is_cancelled() {
                                    return Err(AntiFraudError::Stats(
                                        pd_stats::StatsError::Cancelled,
                                    ));
                                }
                                if db.is_upload_tombstoned(rec.upload_id) {
                                    continue;
                                }
                                if (rec.preflop_flags & pf_flags::SAW_FLOP) == 0 {
                                    continue;
                                }
                                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                    continue;
                                };
                                if db.is_upload_tombstoned(hand.upload_id)
                                    || hand.n_players < 2
                                    || hand.event_count == 0
                                    || !compiled.matches_hand(hand, &rec)
                                    || !matches_decision_stacks_for_rec(seg, hand, &rec, &compiled)?
                                {
                                    continue;
                                }
                                opp_recs.push((rec.hand_local_idx, rec.seat_idx));
                            }
                            if opp_recs.is_empty() {
                                continue;
                            }
                            opp_recs.sort_unstable();
                            opp_recs.dedup_by_key(|x| x.0);
                            for &(h_idx, seat_idx) in &opp_recs {
                                let hand = &hands[h_idx as usize];
                                let ev_slice: &[EventV2Rec] = if !is_v2 {
                                    seg.try_hand_events_v1(hand)?
                                } else {
                                    let b_idx = seg.event_block_for_hand_idx(h_idx);
                                    if cur_ev_blk.as_ref().is_none_or(|(b, _, _)| *b != b_idx) {
                                        cur_ev_blk = seg
                                            .read_event_block_ephemeral(b_idx)?
                                            .map(|(_, _, base_off, buf)| (b_idx, base_off, buf));
                                    }
                                    if let Some((_, base_off, ref buf)) = cur_ev_blk {
                                        let s_off =
                                            hand.event_offset.saturating_sub(base_off) as usize;
                                        let e_off = s_off.saturating_add(hand.event_count as usize);
                                        buf.get(s_off..e_off).unwrap_or(&[])
                                    } else {
                                        &[]
                                    }
                                };
                                let (_, seat_post_aggr, seat_post_decs) =
                                    count_postflop_events(ev_slice);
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
            let (z_opt, is_constant_transfer) = if sigma > 1e-9 && n_f > 1.0 {
                (Some(mean / (sigma / n_f.sqrt())), false)
            } else if mean.abs() > 1e-9 && n_f >= cfg.min_h2h_pots.max(2) as f64 {
                // Zero variance with consistent non-zero one-way transfer across >=2 H2H pots: surface without fabricating z.
                (None, true)
            } else {
                (None, false)
            };
            let triggered = cfg.include_all_h2h_pairs
                || z_opt.is_some_and(|z| z.abs() >= cfg.min_chipdump_z)
                || is_constant_transfer;
            if triggered {
                if let Some(z) = z_opt {
                    z_vals.push(z.abs());
                }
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
                    z_score: z_opt.map(f64::abs),
                    p_value_two_sided: z_opt.map(normal_p_two_sided),
                    constant_transfer: is_constant_transfer,
                    h2h_showdowns: acc.h2h_showdowns,
                    receiver_sd_wins: recv_sd_wins,
                    evidence_hand_uids: ev_uids,
                });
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
        b.constant_transfer
            .cmp(&a.constant_transfer)
            .then_with(|| {
                b.z_score
                    .unwrap_or(0.0)
                    .total_cmp(&a.z_score.unwrap_or(0.0))
            })
            .then_with(|| b.net_transfer_bb.total_cmp(&a.net_transfer_bb))
    });
    softplay_candidates.sort_by(|a, b| {
        a.aggr_ratio
            .unwrap_or(1.0)
            .total_cmp(&b.aggr_ratio.unwrap_or(1.0))
            .then_with(|| b.h2h_pots.cmp(&a.h2h_pots))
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
