//! 6-component pairwise player similarity engine, Pearson Chi-squared mixed-cell test,
//! and exact multivariate hypergeometric `thinning_null` control test.
//!
//! Components:
//! 1. `pre_stats`    — Preflop core frequencies (VPIP, PFR, RFI, 3Bet, 4Bet, Fold/Call vs 3Bet, ColdCall, Limp, Squeeze, Blinds vs Open)
//! 2. `pre_ranges`   — Mixed-cell `(position, combo_169)` action distributions (RFI / Def vs Open / vs 3Bet)
//! 3. `open_sizes`   — Preflop open sizing distribution across exact integer BB buckets per position
//! 4. `post_stats`   — Postflop frequencies (CBet, Barrels, Fold/Call/Raise vs CBet, XR, Donk, Delay, Probe, WTSD, W$SD, WWSF, AFq)
//! 5. `post_sizes`   — Postflop bet/raise sizing distributions in exact integer `% pot` basis-point buckets by street
//! 6. `post_by_hand` — Postflop action x sizing cells broken down by 6 hand strength categories (`Air/Draw/Weak/Medium/Strong/Monster`)
//!
//! Strictly NO medians anywhere (only Mean / Sum / n / Min..Max / sigma).

use crate::behavioral::{
    AntifraudSidecarView, DBOOL_EFF_ALLIN, DBOOL_IS_IP_ALL, DBOOL_IS_OOP_ALL, DBOOL_STRICT_ALLIN,
};
use crate::error::{AntiFraudError, Result};
use crate::spin_blast::{
    build_spin_blast_profile, SpinBlastConfig, SpinBlastProfileReport,
};
use crate::stats_math::{
    antifraud_pool, chi2_sf, sample_multivariate_hypergeometric, HonestSummary, SplitMix64,
};
use pd_model::{
    ev_flags, hand_flags, pf_flags, ratio_bp, ActionKind, Card, EventV2Rec, HandRec, PlayerHandRec,
    Position, Room, Street,
};
use pd_stats::decisions_sidecar::SEAT_FLAG_NEEDS_FULL_REPLAY;
use pd_stats::{canonical_hero_position, default_registry, QueryFilter, StatEngine, Subject};
use pd_storage::{
    Database, EventSuperchunkCursor as StorageEventCursor, EventSuperchunkScratch, SegmentReader,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

/// Preflop core stats tracked in `pre_stats`.
pub const PRE_STAT_KEYS: [&str; 12] = [
    "VPIP",
    "PFR",
    "RFI",
    "3Bet",
    "4Bet",
    "Fold to 3Bet",
    "Call 3Bet",
    "Cold Call",
    "Limp",
    "Squeeze",
    "Fold BB to Open",
    "Fold SB to Open",
];

/// Postflop core stats tracked in `post_stats`.
pub const POST_STAT_KEYS: [&str; 15] = [
    "CBet Flop",
    "Double Barrel",
    "Triple Barrel",
    "Fold to CBet",
    "Call CBet",
    "Raise CBet",
    "Check-Raise Flop",
    "Check-Raise Turn",
    "Donk Bet Flop",
    "Delay CBet",
    "Probe Turn",
    "WTSD",
    "W$SD",
    "WWSF",
    "AFQ",
];

/// Exact integer BB bucket upper edges (in hundredths of BB: `200 = 2.00 bb`).
const OPEN_SIZE_EDGES_BB_CENTS: [i64; 7] = [200, 225, 250, 300, 350, 450, 600];
/// Exact integer postflop `% pot` bucket upper edges (in bp: `2500 = 25.00%`).
const POST_SIZE_EDGES_BP: [i64; 9] = [2500, 3500, 4500, 5500, 6700, 8000, 10000, 13000, 20000];

/// Decode 6-level postflop hand category directly from `PlayerHandRec::{flop,turn,river}_hand_class`
/// (`0=Air, 1=Draw, 2=Weak, 3=Medium, 4=Strong, 5=Monster`).
#[inline]
fn decode_postflop_cat(raw: u8) -> Option<u8> {
    if (raw & 0x80) == 0 {
        return None;
    }
    let cls = raw & 0x0F;
    let has_draw = (raw & 0x70) != 0;
    Some(match cls {
        10..=15 => 5, // Monster
        8..=9 => 4,   // Strong
        6..=7 => 3,   // Medium
        3..=5 => 2,   // Weak
        _ => {
            if has_draw {
                1 // Draw
            } else {
                0 // Air
            }
        }
    })
}

#[inline]
fn open_size_bucket(total_bet_bb_cents: i64) -> usize {
    for (i, &edge) in OPEN_SIZE_EDGES_BB_CENTS.iter().enumerate() {
        if total_bet_bb_cents < edge {
            return i;
        }
    }
    OPEN_SIZE_EDGES_BB_CENTS.len()
}

#[inline]
fn post_size_bucket(pot_bp: i64) -> usize {
    for (i, &edge) in POST_SIZE_EDGES_BP.iter().enumerate() {
        if pot_bp < edge {
            return i;
        }
    }
    POST_SIZE_EDGES_BP.len()
}

/// Compact behavioral fingerprint of a player across all 6 similarity components.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PlayerFingerprint {
    pub player_id: u64,
    pub player_name: String,
    pub room: String,
    pub hands: u64,
    pub first_timestamp_utc: Option<i64>,
    pub last_timestamp_utc: Option<i64>,
    /// Component 1: Preflop core stats `(actions, opps)`.
    pub pre_stats: BTreeMap<String, (u64, u64)>,
    /// Component 2: Preflop mixed cells `(spot_tag, position, combo_169)` -> `[fold, call, raise]`.
    pub pre_ranges: BTreeMap<String, Vec<u64>>,
    /// Component 3: Preflop open sizing counts by `(position_or_ALL)` -> 8 BB buckets.
    pub open_sizes: BTreeMap<String, Vec<u64>>,
    /// Component 4: Postflop core stats `(actions, opps)`.
    pub post_stats: BTreeMap<String, (u64, u64)>,
    /// Component 5: Postflop sizing counts by `(street_spot)` -> 10 `% pot` buckets.
    pub post_sizes: BTreeMap<String, Vec<u64>>,
    /// Component 6: Postflop `(street:spot:cat)` -> `[check/fold, small_bet/call, med_bet/raise, large_bet]` mixed cells.
    pub post_by_hand: BTreeMap<String, Vec<u64>>,
}

/// Configuration for mixed-cell Chi-squared and 6-component pairwise similarity.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SimilarityConfig {
    /// Minimum decisions per player in a cell to include it in the mixed-cell test (default 5).
    pub min_cell_n: u64,
    /// Maximum dominant-action share in pooled cell `(A+B)` to be considered mixed (default 0.85).
    pub max_dominant_share: f64,
    /// Minimum degrees of freedom required for a Chi-squared test verdict (default 5).
    pub min_df: usize,
    /// Compatibility p-value threshold (default 0.01).
    pub p_threshold: f64,
    /// Minimum opportunities per stat in `pre_stats` / `post_stats` (default 10).
    pub min_stat_opps: u64,
    /// Optional component weights `[pre_stats, pre_ranges, open_sizes, post_stats, post_sizes, post_by_hand]`.
    pub weights: [f64; 6],
    /// Optional domain preset (`None` = standard 6-component behavioral; `"spin_blast"` adds 1-bb Spin/BLAST comparison + reports).
    #[serde(default)]
    pub preset: Option<String>,
}

impl Default for SimilarityConfig {
    fn default() -> Self {
        Self {
            min_cell_n: 5,
            max_dominant_share: 0.85,
            min_df: 5,
            p_threshold: 0.01,
            min_stat_opps: 10,
            weights: [1.0, 2.0, 1.5, 1.0, 1.5, 2.0],
            preset: None,
        }
    }
}

/// Result of Pearson Chi-squared 2xk mixed-cell homogeneity test (exact parity with `module_fingerprints.py`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MixedCellTestResult {
    pub chi2: Option<f64>,
    pub df: usize,
    pub chi2_per_df: Option<f64>,
    pub p_value: Option<f64>,
    pub cells_used: usize,
    pub sample_a: u64,
    pub sample_b: u64,
    pub compatible: Option<bool>,
}

/// Run exact Pearson 2xk Chi-squared homogeneity test over mixed cells only.
///
/// For each shared key with `sum(a) >= min_cell`, `sum(b) >= min_cell`, and
/// `max(a_j + b_j) / (ta + tb) <= max_dominant_share`, accumulates
/// `sum_j [(a_j - E_aj)^2 / E_aj + (b_j - E_bj)^2 / E_bj]` with `k_active - 1` degrees of freedom.
pub fn chi2_mixed_cells(
    cells_a: &BTreeMap<String, Vec<u64>>,
    cells_b: &BTreeMap<String, Vec<u64>>,
    min_cell: u64,
    max_dominant_share: f64,
    min_df: usize,
    p_threshold: f64,
) -> MixedCellTestResult {
    let mut chi2 = 0.0f64;
    let mut df = 0usize;
    let mut cells_used = 0usize;
    let mut sample_a = 0u64;
    let mut sample_b = 0u64;

    for (key, a) in cells_a {
        let Some(b) = cells_b.get(key) else {
            continue;
        };
        if a.len() != b.len() || a.len() < 2 {
            continue;
        }
        let ta: u64 = a.iter().sum();
        let tb: u64 = b.iter().sum();
        if ta < min_cell || tb < min_cell {
            continue;
        }
        let n_tot = ta + tb;
        let max_col = a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| x + y)
            .max()
            .unwrap_or(0);
        if (max_col as f64) / (n_tot as f64) > max_dominant_share {
            continue;
        }

        let mut active_cols = 0usize;
        let ta_f = ta as f64;
        let tb_f = tb as f64;
        let n_f = n_tot as f64;
        for (&x, &y) in a.iter().zip(b.iter()) {
            let col_tot = x + y;
            if col_tot == 0 {
                continue;
            }
            let t_f = col_tot as f64;
            let ea = ta_f * t_f / n_f;
            let eb = tb_f * t_f / n_f;
            let dx = (x as f64) - ea;
            let dy = (y as f64) - eb;
            chi2 += (dx * dx) / ea + (dy * dy) / eb;
            active_cols += 1;
        }
        if active_cols >= 2 {
            df += active_cols - 1;
            cells_used += 1;
            sample_a += ta;
            sample_b += tb;
        }
    }

    if df < min_df {
        return MixedCellTestResult {
            chi2: None,
            df,
            chi2_per_df: None,
            p_value: None,
            cells_used,
            sample_a,
            sample_b,
            compatible: None,
        };
    }

    let p = chi2_sf(chi2, df);
    let ratio = chi2 / (df as f64);
    MixedCellTestResult {
        chi2: Some(chi2),
        df,
        chi2_per_df: Some(ratio),
        p_value: Some(p),
        cells_used,
        sample_a,
        sample_b,
        compatible: Some(p >= p_threshold),
    }
}

/// Similarity result for a single component among the 6 behavioral dimensions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComponentSimilarity {
    pub component: String,
    /// Similarity in `[0.0, 1.0]` (`1.0` = identical, `None` = insufficient sample / `NO_DATA`).
    pub similarity: Option<f64>,
    /// Mean absolute distance / Jensen-Shannon divergence (`None` when `NO_DATA`).
    pub distance: Option<f64>,
    pub chi2: Option<f64>,
    pub df: usize,
    pub p_value: Option<f64>,
    pub cells_used: usize,
    pub sample_a: u64,
    pub sample_b: u64,
    pub compatible: Option<bool>,
}

/// Complete 6-component pairwise similarity report between two players.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PairwiseSimilarityReport {
    pub player_a_id: u64,
    pub player_a_name: String,
    pub player_a_hands: u64,
    pub player_b_id: u64,
    pub player_b_name: String,
    pub player_b_hands: u64,
    pub components: Vec<ComponentSimilarity>,
    /// Weighted composite similarity in `[0.0, 1.0]` across available components (`None` if 0 available).
    pub composite_similarity: Option<f64>,
    pub available_components: usize,
    /// Honest Mean / Sum / n / Min..Max / sigma across available component similarities (NO medians).
    pub component_summary: HonestSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spin_blast_a: Option<SpinBlastProfileReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spin_blast_b: Option<SpinBlastProfileReport>,
}

/// Extract a player's 6-component behavioral fingerprint directly from `.pddb`.
pub fn extract_player_fingerprint(
    db: &Database,
    player_id: u64,
    query: &QueryFilter,
) -> Result<PlayerFingerprint> {
    extract_player_fingerprint_cancellable(db, player_id, query, &|| false)
}

const POS_TAG_COUNT: usize = 13; // 0..=11 = Position u8, 12 = "HU"
const POS_TAG_HU: u8 = 12;
const PRE_RANGES_SLOTS: usize = 3 * POS_TAG_COUNT * 169;
const SIM_EVENT_CHUNK_BLOCKS: usize = 32;

#[inline]
fn pre_range_slot(spot_i: u8, pos_i: u8, c169: u8) -> usize {
    ((spot_i as usize) * POS_TAG_COUNT + (pos_i as usize)) * 169 + (c169 as usize)
}

/// Exact zero-event skip check for fingerprint extraction (100% bit-exact):
/// - If hero neither VPIP'd nor saw any postflop street:
///   - `open_sizes` (preflop bet/raise/allin -> VPIP) cannot fire;
///   - `post_sizes` & `post_by_hand` (postflop decisions -> SAW_FLOP/TURN/RIVER) cannot fire;
///   - `pre_ranges` cannot fire if hero has no valid 2-card holdem combo OR got a `BB_WALK` (zero decisions).
#[inline]
fn rec_needs_fingerprint_events(rec: &PlayerHandRec) -> bool {
    const ACTIVE_MASK: u64 =
        pf_flags::VPIP | pf_flags::SAW_FLOP | pf_flags::SAW_TURN | pf_flags::SAW_RIVER;
    if (rec.preflop_flags & ACTIVE_MASK) != 0 {
        return true;
    }
    if (rec.preflop_flags & pf_flags::BB_WALK) != 0 {
        return false;
    }
    rec.hole_len == 2
        && Card::matrix_169_index(Card(rec.hole_cards[0]), Card(rec.hole_cards[1])).is_some()
}

/// Partition a `hand_local_idx`-sorted slice into disjoint block-aligned chunks spanning at most
/// `SIM_EVENT_CHUNK_BLOCKS` event blocks each. Guarantees zero duplicate block decompression and
/// eliminates coarse segment wave tails on heterogeneous P/E-core CPUs.
pub(crate) fn split_sorted_into_block_chunks<T>(
    seg: &SegmentReader,
    items: &[T],
    hand_idx_fn: impl Fn(&T) -> u32,
) -> Vec<(usize, usize, usize)> {
    if items.is_empty() {
        return Vec::new();
    }
    if !seg.is_v2() {
        // V1 zero-copy mmap: split by ~4,096 items for even parallelism.
        const V1_CHUNK: usize = 4_096;
        let mut out = Vec::with_capacity((items.len() + V1_CHUNK - 1) / V1_CHUNK);
        let mut start = 0usize;
        while start < items.len() {
            let end = (start + V1_CHUNK).min(items.len());
            out.push((start, end, 0));
            start = end;
        }
        return out;
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut first_b = seg.event_block_for_hand_idx(hand_idx_fn(&items[0]));
    let mut last_b = first_b;
    for (i, item) in items.iter().enumerate().skip(1) {
        let b = seg.event_block_for_hand_idx(hand_idx_fn(item));
        if b != last_b && b.saturating_sub(first_b) >= SIM_EVENT_CHUNK_BLOCKS {
            chunks.push((start, i, last_b));
            start = i;
            first_b = b;
            last_b = b;
        } else {
            last_b = b;
        }
    }
    chunks.push((start, items.len(), last_b));
    chunks
}

/// Process a block-aligned slice of sorted items by loading each referenced event block ONCE
/// (direct slice indexing, zero per-hand cursor lookup overhead) and reusing `scratch`.
pub(crate) fn for_each_hand_events_in_chunk<T, F, C>(
    seg: &SegmentReader,
    items: &[T],
    last_b_idx: usize,
    scratch: &mut EventSuperchunkScratch,
    is_cancelled: &C,
    hand_idx_fn: impl Fn(&T) -> u32,
    mut on_hand: F,
) -> Result<()>
where
    F: FnMut(&T, &HandRec, &[EventV2Rec]),
    C: Fn() -> bool + Sync,
{
    if items.is_empty() {
        return Ok(());
    }
    let hands = seg.hands();
    if !seg.is_v2() {
        for (i, item) in items.iter().enumerate() {
            if (i & 0xFF) == 0 && is_cancelled() {
                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
            }
            let hand = &hands[hand_idx_fn(item) as usize];
            if hand.event_count == 0 {
                continue;
            }
            on_hand(item, hand, seg.hand_events(hand));
        }
        return Ok(());
    }

    let cancel_flag = AtomicBool::new(false);
    let owned_scratch = std::mem::take(scratch);
    let mut cursor =
        StorageEventCursor::from_scratch_with_max_blocks(seg, owned_scratch, SIM_EVENT_CHUNK_BLOCKS);
    let mut res = Ok(());
    let mut i = 0usize;
    let n = items.len();
    while i < n {
        if is_cancelled() {
            cancel_flag.store(true, Ordering::Relaxed);
            res = Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
            break;
        }
        let h_idx0 = hand_idx_fn(&items[i]);
        let b_idx = seg.event_block_for_hand_idx(h_idx0);
        // Find contiguous run of items inside this exact event block.
        let mut j = i + 1;
        while j < n && seg.event_block_for_hand_idx(hand_idx_fn(&items[j])) == b_idx {
            j += 1;
        }
        let bounded_last = if n - i >= 4 { last_b_idx } else { b_idx };
        match cursor.load_block_bounded(b_idx, bounded_last, Some(&cancel_flag)) {
            Ok(Some((_, _, first_off, blk_events))) => {
                for item in &items[i..j] {
                    let hand = &hands[hand_idx_fn(item) as usize];
                    if hand.event_count == 0 {
                        continue;
                    }
                    let Some(rel_start_u64) = hand.event_offset.checked_sub(first_off) else {
                        res = Err(AntiFraudError::Storage(pd_storage::StorageError::Corrupt {
                            path: seg.dir().join("event_blocks.idx"),
                            detail: format!("invalid event offset for hand {}", hand.hand_uid),
                        }));
                        break;
                    };
                    let start = rel_start_u64 as usize;
                    let end = start.saturating_add(hand.event_count as usize);
                    let Some(ev_slice) = blk_events.get(start..end) else {
                        res = Err(AntiFraudError::Storage(pd_storage::StorageError::Corrupt {
                            path: seg.dir().join("events.zst"),
                            detail: format!("truncated event slice for hand {}", hand.hand_uid),
                        }));
                        break;
                    };
                    on_hand(item, hand, ev_slice);
                }
                if res.is_err() {
                    break;
                }
            }
            Ok(None) => {
                let hand = &hands[h_idx0 as usize];
                res = Err(AntiFraudError::Storage(pd_storage::StorageError::Corrupt {
                    path: seg.dir().join("event_blocks.idx"),
                    detail: format!(
                        "missing event block {b_idx} for hand {}",
                        hand.hand_uid
                    ),
                }));
                break;
            }
            Err(pd_storage::StorageError::Cancelled) => {
                res = Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                break;
            }
            Err(e) => {
                res = Err(AntiFraudError::Storage(e));
                break;
            }
        }
        i = j;
    }
    *scratch = cursor.into_scratch();
    res
}

#[inline]
fn pos_tag_str(pos_idx: u8) -> &'static str {
    if pos_idx == POS_TAG_HU {
        "HU"
    } else {
        Position::from_u8(pos_idx).as_str()
    }
}

/// Compact zero-String-allocation, zero-SipHash per-player accumulator for behavioral fingerprint
/// extraction. Converts into the exact `BTreeMap<String, Vec<u64>>` fields of `PlayerFingerprint`
/// once at the end.
struct FingerprintAcc {
    hands: u64,
    first_timestamp_utc: Option<i64>,
    last_timestamp_utc: Option<i64>,
    /// Lazily allocated flat `(spot_idx [0..3], pos_idx [0..13], combo_169 [0..169]) -> [fold, call, raise]`.
    pre_ranges: Vec<[u64; 3]>,
    open_sizes: [[u64; OPEN_SIZE_EDGES_BB_CENTS.len() + 1]; POS_TAG_COUNT],
    open_sizes_seen: [bool; POS_TAG_COUNT],
    /// `[street 0..3][role 0=bet,1=raise][bucket 0..10]`
    post_sizes: [[[u64; POST_SIZE_EDGES_BP.len() + 1]; 2]; 3],
    post_sizes_seen: [[bool; 2]; 3],
    /// `[street 0..3][ip 0=ip,1=oop,2=mid][cat 0..6][4]`
    post_by_hand_bet: [[[[u64; 4]; 6]; 3]; 3],
    post_by_hand_bet_seen: [[[bool; 6]; 3]; 3],
    /// `[street 0..3][ip 0=ip,1=oop,2=mid][cat 0..6][3]`
    post_by_hand_resp: [[[[u64; 3]; 6]; 3]; 3],
    post_by_hand_resp_seen: [[[bool; 6]; 3]; 3],
}

impl Default for FingerprintAcc {
    fn default() -> Self {
        Self {
            hands: 0,
            first_timestamp_utc: None,
            last_timestamp_utc: None,
            pre_ranges: Vec::new(),
            open_sizes: [[0; OPEN_SIZE_EDGES_BB_CENTS.len() + 1]; POS_TAG_COUNT],
            open_sizes_seen: [false; POS_TAG_COUNT],
            post_sizes: [[[0; POST_SIZE_EDGES_BP.len() + 1]; 2]; 3],
            post_sizes_seen: [[false; 2]; 3],
            post_by_hand_bet: [[[[0; 4]; 6]; 3]; 3],
            post_by_hand_bet_seen: [[[false; 6]; 3]; 3],
            post_by_hand_resp: [[[[0; 3]; 6]; 3]; 3],
            post_by_hand_resp_seen: [[[false; 6]; 3]; 3],
        }
    }
}

impl FingerprintAcc {
    #[inline]
    fn record_pre_range(&mut self, spot_i: u8, pos_i: u8, c169: u8, slot: usize) {
        if self.pre_ranges.is_empty() {
            self.pre_ranges = vec![[0u64; 3]; PRE_RANGES_SLOTS];
        }
        let idx = pre_range_slot(spot_i, pos_i, c169);
        self.pre_ranges[idx][slot] += 1;
    }

    fn merge(&mut self, other: &mut Self) {
        self.hands += other.hands;
        if let Some(t) = other.first_timestamp_utc {
            self.first_timestamp_utc = Some(self.first_timestamp_utc.map_or(t, |cur| cur.min(t)));
        }
        if let Some(t) = other.last_timestamp_utc {
            self.last_timestamp_utc = Some(self.last_timestamp_utc.map_or(t, |cur| cur.max(t)));
        }
        if !other.pre_ranges.is_empty() {
            if self.pre_ranges.is_empty() {
                self.pre_ranges = std::mem::take(&mut other.pre_ranges);
            } else {
                for (dst, src) in self.pre_ranges.iter_mut().zip(other.pre_ranges.iter()) {
                    dst[0] += src[0];
                    dst[1] += src[1];
                    dst[2] += src[2];
                }
            }
        }
        for p in 0..POS_TAG_COUNT {
            if other.open_sizes_seen[p] {
                self.open_sizes_seen[p] = true;
                for b in 0..self.open_sizes[p].len() {
                    self.open_sizes[p][b] += other.open_sizes[p][b];
                }
            }
        }
        for st in 0..3 {
            for r in 0..2 {
                if other.post_sizes_seen[st][r] {
                    self.post_sizes_seen[st][r] = true;
                    for b in 0..self.post_sizes[st][r].len() {
                        self.post_sizes[st][r][b] += other.post_sizes[st][r][b];
                    }
                }
            }
            for ip in 0..3 {
                for cat in 0..6 {
                    if other.post_by_hand_bet_seen[st][ip][cat] {
                        self.post_by_hand_bet_seen[st][ip][cat] = true;
                        for b in 0..4 {
                            self.post_by_hand_bet[st][ip][cat][b] +=
                                other.post_by_hand_bet[st][ip][cat][b];
                        }
                    }
                    if other.post_by_hand_resp_seen[st][ip][cat] {
                        self.post_by_hand_resp_seen[st][ip][cat] = true;
                        for b in 0..3 {
                            self.post_by_hand_resp[st][ip][cat][b] +=
                                other.post_by_hand_resp[st][ip][cat][b];
                        }
                    }
                }
            }
        }
    }

    fn write_into_fingerprint(&self, fp: &mut PlayerFingerprint) {
        fp.hands = self.hands;
        fp.first_timestamp_utc = self.first_timestamp_utc;
        fp.last_timestamp_utc = self.last_timestamp_utc;

        const SPOT_NAMES: [&str; 3] = ["RFI", "DEF", "V3B"];
        const ST_NAMES: [&str; 3] = ["flop", "turn", "river"];
        const ROLE_NAMES: [&str; 2] = ["bet", "raise"];
        const IP_NAMES: [&str; 3] = ["ip", "oop", "mid"];

        if !self.pre_ranges.is_empty() {
            for (idx, cnt) in self.pre_ranges.iter().copied().enumerate() {
                if (cnt[0] | cnt[1] | cnt[2]) == 0 {
                    continue;
                }
                let c169 = (idx % 169) as u8;
                let rem = idx / 169;
                let pos_i = (rem % POS_TAG_COUNT) as u8;
                let spot_i = rem / POS_TAG_COUNT;
                let tag = SPOT_NAMES[spot_i];
                let pos = pos_tag_str(pos_i);
                fp.pre_ranges
                    .insert(format!("{tag}:{pos}:{c169}"), cnt.to_vec());
            }
        }
        for p in 0..POS_TAG_COUNT {
            if self.open_sizes_seen[p] {
                let pos = pos_tag_str(p as u8);
                fp.open_sizes
                    .insert(format!("POS_{pos}"), self.open_sizes[p].to_vec());
            }
        }
        for st in 0..3 {
            let st_name = ST_NAMES[st];
            for r in 0..2 {
                if self.post_sizes_seen[st][r] {
                    fp.post_sizes.insert(
                        format!("{st_name}:{}", ROLE_NAMES[r]),
                        self.post_sizes[st][r].to_vec(),
                    );
                }
            }
            for ip in 0..3 {
                let ip_tag = IP_NAMES[ip];
                for cat in 0..6 {
                    if self.post_by_hand_bet_seen[st][ip][cat] {
                        fp.post_by_hand.insert(
                            format!("{st_name}:bet:{ip_tag}:cat{cat}"),
                            self.post_by_hand_bet[st][ip][cat].to_vec(),
                        );
                    }
                    if self.post_by_hand_resp_seen[st][ip][cat] {
                        fp.post_by_hand.insert(
                            format!("{st_name}:resp:{ip_tag}:cat{cat}"),
                            self.post_by_hand_resp[st][ip][cat].to_vec(),
                        );
                    }
                }
            }
        }
    }
}

/// Try to accumulate ALL 4 event-derived fingerprint components directly from zero-copy
/// `decisions_hot.bin` + `decisions_lines.bin` (+ optional `decisions_num.bin`) with ZERO
/// `events.zst` decompression. Pre-validates every decision before mutating `fp` so returning
/// `false` guarantees zero partial updates and clean `EventSuperchunkCursor` fallback.
fn try_accumulate_hand_from_sidecar(
    fp: &mut FingerprintAcc,
    sidecar: &AntifraudSidecarView,
    hand: &HandRec,
    player: &PlayerHandRec,
) -> bool {
    if player.seat_idx >= 16
        || (hand.flags & (hand_flags::HAS_STRADDLE | hand_flags::HAS_BOMB_POT)) != 0
    {
        return false;
    }
    let bb = hand.bb_units.max(1);
    if (player.preflop_flags & pf_flags::HAD_ALLIN) != 0 && player.starting_stack <= bb * 2 {
        return false;
    }
    let Some(s_pos) = sidecar.find_seat(player.hand_local_idx as usize, player.seat_idx) else {
        return false;
    };
    let seat = sidecar.seats_hot()[s_pos];
    if (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) != 0 {
        return false;
    }
    if seat.dec_count == 0 {
        return true;
    }
    let Some(decs_lines) = sidecar.decs_lines() else {
        return false;
    };
    let decs_hot = sidecar.decs_hot();
    let d_start = seat.dec_start as usize;
    let d_end = d_start.saturating_add(seat.dec_count as usize);
    if d_end > decs_hot.len() || d_end > decs_lines.len() {
        return false;
    }
    let decs_num = sidecar.decs_num();
    let h_meta_opt = sidecar
        .hands_line_meta()
        .and_then(|m| m.get(player.hand_local_idx as usize));
    let bet_sizes_opt = sidecar.bet_sizes();

    // Pass 1 (pre-validation, ~5 ns, zero mutations to `fp`): confirm every decision is 100% exact.
    {
        let mut hero_pre_acted = false;
        let mut hero_opened_pre = false;
        for d in d_start..d_end {
            let d_line = decs_lines[d];
            if d_line.n_short > 0 {
                return false;
            }
            let d_hot = decs_hot[d];
            let st_u8 = d_hot.street_u8();
            let act = d_hot.action();
            if st_u8 == 0 {
                // Guard rare preflop all-ins before hero (short-stack <= 1bb all-in limp vs raise).
                const DBOOL_PRE_ALLIN: u32 = (1 << 0) | (1 << 23) | (1 << 25);
                if (d_line.bool_flags & DBOOL_PRE_ALLIN) != 0
                    || d_line.n_active_with_chips < d_line.n_street
                {
                    return false;
                }
                let spot_idx: Option<u8> =
                    if !hero_pre_acted && d_line.n_bets == 0 && d_line.n_limpers == 0 {
                        Some(0)
                    } else if !hero_pre_acted && d_line.n_bets == 1 {
                        Some(1)
                    } else if hero_opened_pre && d_line.n_bets == 2 {
                        Some(2)
                    } else {
                        None
                    };
                if spot_idx == Some(0)
                    && matches!(act, ActionKind::Raise | ActionKind::Bet | ActionKind::AllIn)
                {
                    hero_opened_pre = true;
                    if (d_line.bool_flags & (DBOOL_STRICT_ALLIN | DBOOL_EFF_ALLIN)) == 0
                        && decs_num.is_none()
                    {
                        // Lean mode: `open_sizes` needs `total_street_bet` (only in `decisions_num` / `events.zst`).
                        return false;
                    }
                }
                hero_pre_acted = true;
            } else if st_u8 <= 3 {
                // Guard any postflop all-in on current street (2-way or multiway) where `vm.rs`
                // `dec_is_ip_all` (`!allin_before_street`) can differ from `canonicalize.rs`
                // `ev.flags & IS_IP_ALL` (`!is_allin_seat && stacks[j] > 0`).
                const DBOOL_ANY_POST_ALLIN: u32 = (1 << 0) | (1 << 4) | (1 << 23);
                if (d_line.bool_flags & DBOOL_ANY_POST_ALLIN) != 0
                    || d_line.n_active_with_chips < d_line.n_street
                {
                    return false;
                }
                if decs_num.is_none()
                    && matches!(act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
                    && d_line.bet_size_off != 0xFF
                {
                    let (Some(hm), Some(bs)) = (h_meta_opt, bet_sizes_opt) else {
                        return false;
                    };
                    let bs_idx =
                        (hm.bet_size_start as usize).saturating_add(d_line.bet_size_off as usize);
                    let Some(&sz_bp) = bs.get(bs_idx) else {
                        return false;
                    };
                    if !sz_bp.is_finite() || sz_bp < 0.0 {
                        return false;
                    }
                    // Fall back to integer `ratio_bp` if float `sz_bp` is within 0.6 bp of ANY
                    // `post_sizes` OR `post_by_hand` (`4500`, `8000`) bucket boundary.
                    for &edge in &POST_SIZE_EDGES_BP {
                        if (sz_bp - (edge as f64)).abs() < 0.6 {
                            return false;
                        }
                    }
                    if (sz_bp - 4500.0).abs() < 0.6 || (sz_bp - 8000.0).abs() < 0.6 {
                        return false;
                    }
                }
            }
        }
    }

    // Pass 2 (apply — guaranteed 100% bit-exact with `accumulate_hand_into_fingerprint_acc`!).
    let is_hu_table = hand.n_players == 2 || (hand.flags & hand_flags::IS_HU_TABLE) != 0;
    let pos_idx: u8 = if is_hu_table {
        POS_TAG_HU
    } else {
        Position::from_u8(canonical_hero_position(hand, player)) as u8
    };
    let combo_opt = if player.hole_len == 2 {
        Card::matrix_169_index(Card(player.hole_cards[0]), Card(player.hole_cards[1]))
    } else {
        None
    };

    let saw_postflop = (player.preflop_flags
        & (pf_flags::SAW_FLOP | pf_flags::SAW_TURN | pf_flags::SAW_RIVER))
        != 0;
    let mut hero_pre_acted = false;
    let mut hero_opened_pre = false;
    for d in d_start..d_end {
        let d_hot = decs_hot[d];
        let d_line = decs_lines[d];
        let st_u8 = d_hot.street_u8();
        let act = d_hot.action();
        if st_u8 == 0 {
            let spot_idx: Option<u8> =
                if !hero_pre_acted && d_line.n_bets == 0 && d_line.n_limpers == 0 {
                    Some(0)
                } else if !hero_pre_acted && d_line.n_bets == 1 {
                    Some(1)
                } else if hero_opened_pre && d_line.n_bets == 2 {
                    Some(2)
                } else {
                    None
                };

            if let (Some(tag_i), Some(c169)) = (spot_idx, combo_opt) {
                if (pos_idx as usize) < POS_TAG_COUNT {
                    match act {
                        ActionKind::Fold => fp.record_pre_range(tag_i, pos_idx, c169, 0),
                        ActionKind::Call | ActionKind::Check => {
                            fp.record_pre_range(tag_i, pos_idx, c169, 1)
                        }
                        ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => {
                            fp.record_pre_range(tag_i, pos_idx, c169, 2)
                        }
                        _ => {}
                    }
                }
            }

            if spot_idx == Some(0)
                && matches!(act, ActionKind::Raise | ActionKind::Bet | ActionKind::AllIn)
            {
                hero_opened_pre = true;
                if (d_line.bool_flags & (DBOOL_STRICT_ALLIN | DBOOL_EFF_ALLIN)) == 0 {
                    if let Some(d_num) = decs_num.and_then(|dn| dn.get(d)) {
                        let bb_cents =
                            ((d_num.total_street_bet as i128) * 100 / (bb as i128)) as i64;
                        let b_idx = open_size_bucket(bb_cents);
                        let p_i = pos_idx as usize;
                        fp.open_sizes_seen[p_i] = true;
                        fp.open_sizes[p_i][b_idx] += 1;
                    }
                }
            }
            hero_pre_acted = true;
            if act == ActionKind::Fold {
                break;
            }
        } else if st_u8 <= 3 {
            if !saw_postflop {
                break;
            }
            let pst = (st_u8 - 1) as usize;
            let nb = d_line.n_bets;
            let pot_bp = if matches!(act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn) {
                if let Some(d_num) = decs_num.and_then(|dn| dn.get(d)) {
                    if d_num.effective_amount > 0 || d_num.amount > 0 {
                        let num = if d_num.effective_amount > 0 {
                            d_num.effective_amount
                        } else {
                            d_num.amount
                        };
                        ratio_bp(num, d_num.pot_before)
                    } else {
                        None
                    }
                } else if d_line.bet_size_off != 0xFF {
                    let hm = h_meta_opt.unwrap();
                    let bs = bet_sizes_opt.unwrap();
                    let sz_bp = bs[(hm.bet_size_start as usize) + (d_line.bet_size_off as usize)];
                    Some(sz_bp.floor() as i64)
                } else {
                    None
                }
            } else {
                None
            };

            if let Some(bp) = pot_bp {
                if (d_line.bool_flags & (DBOOL_STRICT_ALLIN | DBOOL_EFF_ALLIN)) == 0 {
                    let b_idx = post_size_bucket(bp);
                    let role_i = if nb == 0 { 0usize } else { 1usize };
                    fp.post_sizes_seen[pst][role_i] = true;
                    fp.post_sizes[pst][role_i][b_idx] += 1;
                }
            }

            let raw_cls = match st_u8 {
                1 => player.flop_hand_class,
                2 => player.turn_hand_class,
                3 => player.river_hand_class,
                _ => 0,
            };
            if let Some(cat) = decode_postflop_cat(raw_cls) {
                let cat_i = cat as usize;
                let ip_i = if (d_line.bool_flags & DBOOL_IS_IP_ALL) != 0 {
                    0usize
                } else if (d_line.bool_flags & DBOOL_IS_OOP_ALL) != 0 {
                    1usize
                } else {
                    2usize
                };
                if nb == 0 {
                    fp.post_by_hand_bet_seen[pst][ip_i][cat_i] = true;
                    let cell = &mut fp.post_by_hand_bet[pst][ip_i][cat_i];
                    if matches!(act, ActionKind::Check) {
                        cell[0] += 1;
                    } else if let Some(bp) = pot_bp {
                        if bp < 4500 {
                            cell[1] += 1;
                        } else if bp < 8000 {
                            cell[2] += 1;
                        } else {
                            cell[3] += 1;
                        }
                    }
                } else {
                    fp.post_by_hand_resp_seen[pst][ip_i][cat_i] = true;
                    let cell = &mut fp.post_by_hand_resp[pst][ip_i][cat_i];
                    match act {
                        ActionKind::Fold => cell[0] += 1,
                        ActionKind::Call => cell[1] += 1,
                        ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => cell[2] += 1,
                        _ => {}
                    }
                }
            }
        }
    }
    true
}

/// Extract a player's 6-component behavioral fingerprint with cooperative cancellation.
pub fn extract_player_fingerprint_cancellable<F: Fn() -> bool + Sync>(
    db: &Database,
    player_id: u64,
    query: &QueryFilter,
    is_cancelled: &F,
) -> Result<PlayerFingerprint> {
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    let info = db
        .get_player(player_id)?
        .ok_or_else(|| AntiFraudError::PlayerNotFound(format!("player_id={player_id}")))?;
    let reg = default_registry();
    let mut stat_keys: Vec<&str> = Vec::with_capacity(PRE_STAT_KEYS.len() + POST_STAT_KEYS.len());
    stat_keys.extend_from_slice(&PRE_STAT_KEYS);
    stat_keys.extend_from_slice(&POST_STAT_KEYS);

    let stat_res = StatEngine::compute_cancellable(
        db,
        &reg,
        &Subject::player(player_id),
        query,
        &stat_keys,
        is_cancelled,
    )?;

    let mut fp = PlayerFingerprint {
        player_id,
        player_name: info.name,
        room: Room::from_u8(info.room_id).as_str().to_string(),
        ..Default::default()
    };

    for &k in &PRE_STAT_KEYS {
        if let Some(r) = stat_res.get(k) {
            fp.pre_stats.insert(k.to_string(), (r.actions, r.opps));
        }
    }
    for &k in &POST_STAT_KEYS {
        if let Some(r) = stat_res.get(k) {
            fp.post_stats.insert(k.to_string(), (r.actions, r.opps));
        }
    }

    // Lock-free, bounded-RAM parallel ephemeral scan over segments touching `player_id`:
    // Phase 2a: read CSR `PlayerHandRec`s, apply filters & exact zero-event skips.
    // Phase 2b: fine-grained 32-block superchunk parallel event decoding (zero P/E-core wave tail,
    // per-block direct slicing, thread-local reusable scratch & zero-SipHash FingerprintAcc).
    let compiled = query.compile(&Subject::player(player_id));
    let overlays = db.card_overlay_view();
    let has_overlays = db.has_overlays();
    let has_tombstones = db.has_tombstoned_uploads();

    let candidate_segs: Vec<&SegmentReader> = db
        .segments()
        .iter()
        .filter(|seg| {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
                return false;
            }
            compiled.segment_may_match(hdr) && seg.player_csr_entry(player_id).is_some()
        })
        .collect();

    struct SegPrepSingle {
        sidecar_acc: Box<FingerprintAcc>,
        matched: Vec<PlayerHandRec>,
    }

    let seg_preps: Vec<SegPrepSingle> = antifraud_pool().install(|| {
        candidate_segs
            .par_iter()
            .map(|seg| -> Result<SegPrepSingle> {
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let mut prep = SegPrepSingle {
                    sidecar_acc: Box::new(FingerprintAcc::default()),
                    matched: Vec::new(),
                };
                let recs = seg.read_player_hands_ephemeral(player_id)?;
                if recs.is_empty() {
                    return Ok(prep);
                }
                let hands = seg.hands();
                let sidecar = AntifraudSidecarView::open(seg, true, true)
                    .or_else(|| AntifraudSidecarView::open(seg, true, false));
                for (rec_idx, mut rec) in recs.into_iter().enumerate() {
                    if (rec_idx & 0xFF) == 0 && is_cancelled() {
                        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                    }
                    if has_tombstones && db.is_upload_tombstoned(rec.upload_id) {
                        continue;
                    }
                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                        continue;
                    };
                    if has_tombstones && db.is_upload_tombstoned(hand.upload_id) {
                        continue;
                    }
                    if has_overlays {
                        overlays.apply(&mut rec);
                    }
                    if !compiled.matches_hand(hand, &rec) {
                        continue;
                    }
                    prep.sidecar_acc.hands += 1;
                    if hand.timestamp_utc > 0 {
                        prep.sidecar_acc.first_timestamp_utc = Some(
                            prep.sidecar_acc
                                .first_timestamp_utc
                                .map_or(hand.timestamp_utc, |t| t.min(hand.timestamp_utc)),
                        );
                        prep.sidecar_acc.last_timestamp_utc = Some(
                            prep.sidecar_acc
                                .last_timestamp_utc
                                .map_or(hand.timestamp_utc, |t| t.max(hand.timestamp_utc)),
                        );
                    }
                    if hand.event_count > 0 && rec_needs_fingerprint_events(&rec) {
                        let handled = sidecar.as_ref().is_some_and(|sc| {
                            try_accumulate_hand_from_sidecar(
                                &mut prep.sidecar_acc,
                                sc,
                                hand,
                                &rec,
                            )
                        });
                        if !handled {
                            prep.matched.push(rec);
                        }
                    }
                }
                if !prep.matched.is_empty() {
                    prep.matched
                        .sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
                }
                Ok(prep)
            })
            .collect::<Result<Vec<_>>>()
    })?;

    let mut total_acc = Box::new(FingerprintAcc::default());
    let mut chunk_tasks: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut seg_matched: Vec<Vec<PlayerHandRec>> = Vec::with_capacity(seg_preps.len());
    for (seg_idx, mut prep) in seg_preps.into_iter().enumerate() {
        total_acc.merge(&mut prep.sidecar_acc);
        if !prep.matched.is_empty() {
            for (s, e, last_b) in
                split_sorted_into_block_chunks(candidate_segs[seg_idx], &prep.matched, |r| {
                    r.hand_local_idx
                })
            {
                chunk_tasks.push((seg_idx, s, e, last_b));
            }
        }
        seg_matched.push(prep.matched);
    }

    if !chunk_tasks.is_empty() {
        // Flat lock-free AtomicUsize work-stealing with one heap-boxed `FingerprintAcc` per worker
        // (eliminates recursive Rayon `try_reduce` stack frames across 10M+ hand chunk lists).
        let next_task = std::sync::atomic::AtomicUsize::new(0);
        let pool = antifraud_pool();
        let n_workers = pool.current_num_threads().min(chunk_tasks.len()).max(1);
        let worker_accs: Result<Vec<Box<FingerprintAcc>>> = pool.install(|| {
            (0..n_workers)
                .into_par_iter()
                .map(|_| -> Result<Box<FingerprintAcc>> {
                    let mut scratch = EventSuperchunkScratch::new();
                    let mut acc = Box::new(FingerprintAcc::default());
                    loop {
                        let idx =
                            next_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx >= chunk_tasks.len() {
                            break;
                        }
                        let (seg_idx, start, end, last_b) = chunk_tasks[idx];
                        let seg = candidate_segs[seg_idx];
                        let slice = &seg_matched[seg_idx][start..end];
                        for_each_hand_events_in_chunk(
                            seg,
                            slice,
                            last_b,
                            &mut scratch,
                            is_cancelled,
                            |r| r.hand_local_idx,
                            |rec, hand, ev_slice| {
                                accumulate_hand_into_fingerprint_acc(
                                    &mut acc, hand, rec, ev_slice,
                                );
                            },
                        )?;
                    }
                    Ok(acc)
                })
                .collect()
        });
        for mut acc in worker_accs? {
            total_acc.merge(&mut acc);
        }
    }

    total_acc.write_into_fingerprint(&mut fp);

    Ok(fp)
}

/// Extract fingerprints for a list of player IDs in a single batched stats pass + single parallel
/// superchunk behavioral/sizing pass across all requested players simultaneously.
pub fn extract_fingerprints_batch(
    db: &Database,
    player_ids: &[u64],
    query: &QueryFilter,
) -> Result<Vec<PlayerFingerprint>> {
    extract_fingerprints_batch_cancellable(db, player_ids, query, &|| false)
}

/// Extract fingerprints for a list of player IDs with cooperative cancellation.
pub fn extract_fingerprints_batch_cancellable<F: Fn() -> bool + Sync>(
    db: &Database,
    player_ids: &[u64],
    query: &QueryFilter,
    is_cancelled: &F,
) -> Result<Vec<PlayerFingerprint>> {
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    if player_ids.is_empty() {
        return Ok(Vec::new());
    }
    if player_ids.len() == 1 {
        return Ok(vec![extract_player_fingerprint_cancellable(
            db,
            player_ids[0],
            query,
            is_cancelled,
        )?]);
    }

    // Validate every player exists & deduplicate while preserving input order.
    let mut unique_pids: Vec<u64> = Vec::with_capacity(player_ids.len());
    let mut unique_infos: Vec<pd_storage::PlayerInfo> = Vec::with_capacity(player_ids.len());
    let mut pid_to_idx: HashMap<u64, usize> = HashMap::with_capacity(player_ids.len());
    for &pid in player_ids {
        if let std::collections::hash_map::Entry::Vacant(e) = pid_to_idx.entry(pid) {
            let info = db
                .get_player(pid)?
                .ok_or_else(|| AntiFraudError::PlayerNotFound(format!("player_id={pid}")))?;
            let idx = unique_pids.len();
            e.insert(idx);
            unique_pids.push(pid);
            unique_infos.push(info);
        }
    }
    let pid_set: HashSet<u64> = unique_pids.iter().copied().collect();

    // Pass 1: Choose sparse parallel per-player CSR vs dense batched full-DB `compute_per_player`
    // based on exact CSR hand counts (avoids scanning 100% of DB when 20 players have <6% of seats!).
    let reg = default_registry();
    let mut stat_keys: Vec<&str> = Vec::with_capacity(PRE_STAT_KEYS.len() + POST_STAT_KEYS.len());
    stat_keys.extend_from_slice(&PRE_STAT_KEYS);
    stat_keys.extend_from_slice(&POST_STAT_KEYS);

    let has_tombstones = db.has_tombstoned_uploads();
    let mut total_db_player_hands = 0u64;
    let mut total_est_hands = 0u64;
    let check_sparse = unique_pids.len() <= 32;
    let mut est_per_pid: Vec<u64> = if check_sparse {
        vec![0u64; unique_pids.len()]
    } else {
        Vec::new()
    };
    for seg in db.segments() {
        let hdr = seg.header();
        if has_tombstones && hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
            continue;
        }
        total_db_player_hands = total_db_player_hands.saturating_add(hdr.n_player_hands);
        if check_sparse {
            for (i, &pid) in unique_pids.iter().enumerate() {
                if let Some(entry) = seg.player_csr_entry(pid) {
                    let c = entry.count as u64;
                    est_per_pid[i] = est_per_pid[i].saturating_add(c);
                    total_est_hands = total_est_hands.saturating_add(c);
                }
            }
        }
    }
    // Use fast per-player `compute_cancellable` (CSR + `decisions_hot.bin`) whenever the batch is
    // <= 32 players covering < 25% of DB seats (e.g. 6-player hero+opponents similarity!).
    // Run dense players (`>= 16_384` hands) sequentially so each gets 100% of `stats_pool()` with
    // zero nested-parallelism contention, while running tiny sparse players in parallel!
    let use_sparse_csr_stats =
        check_sparse && total_est_hands.saturating_mul(4) < total_db_player_hands;

    let batch_stats: HashMap<u64, HashMap<String, pd_stats::StatResult>> = if use_sparse_csr_stats {
        let mut out_map: HashMap<u64, HashMap<String, pd_stats::StatResult>> =
            HashMap::with_capacity(unique_pids.len());
        let mut light_pids: Vec<u64> = Vec::new();
        for (&pid, &est) in unique_pids.iter().zip(est_per_pid.iter()) {
            if est >= 16_384 {
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let res = StatEngine::compute_cancellable(
                    db,
                    &reg,
                    &Subject::player(pid),
                    query,
                    &stat_keys,
                    is_cancelled,
                )?;
                out_map.insert(pid, res);
            } else {
                light_pids.push(pid);
            }
        }
        if !light_pids.is_empty() {
            let per_pid: Vec<(u64, HashMap<String, pd_stats::StatResult>)> =
                antifraud_pool().install(|| {
                    light_pids
                        .par_iter()
                        .map(|&pid| -> Result<(u64, HashMap<String, pd_stats::StatResult>)> {
                            if is_cancelled() {
                                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                            }
                            let res = StatEngine::compute_cancellable(
                                db,
                                &reg,
                                &Subject::player(pid),
                                query,
                                &stat_keys,
                                is_cancelled,
                            )?;
                            Ok((pid, res))
                        })
                        .collect::<Result<Vec<_>>>()
                })?;
            out_map.extend(per_pid);
        }
        out_map
    } else {
        StatEngine::compute_per_player_cancellable(
            db,
            &reg,
            query,
            &stat_keys,
            0,
            Some(&pid_set),
            is_cancelled,
        )?
    };

    // Pass 2: ONE parallel superchunk event pass extracting behavioral/sizing/ranges for ALL target players!
    let compiled = query.compile(&Subject::AllPlayers);
    let overlays = db.card_overlay_view();
    let has_overlays = db.has_overlays();
    let members_sorted: Vec<(u64, Option<i64>, Option<i64>)> = {
        let mut m: Vec<(u64, Option<i64>, Option<i64>)> =
            unique_pids.iter().map(|&pid| (pid, None, None)).collect();
        m.sort_unstable_by_key(|x| x.0);
        m
    };
    let use_csr_multi = unique_pids.len() <= 64;

    let candidate_segs: Vec<&SegmentReader> = db
        .segments()
        .iter()
        .filter(|seg| {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
                return false;
            }
            if !compiled.segment_may_match(hdr) {
                return false;
            }
            if use_csr_multi {
                unique_pids
                    .iter()
                    .any(|&pid| seg.player_csr_entry(pid).is_some())
            } else {
                true
            }
        })
        .collect();

    let n_unique = unique_pids.len();

    struct SegPrepBatch {
        sidecar_accs: HashMap<usize, FingerprintAcc>,
        matched: Vec<(u32, u8, usize, PlayerHandRec)>,
    }

    let seg_preps: Vec<SegPrepBatch> = antifraud_pool().install(|| {
        candidate_segs
            .par_iter()
            .map(|seg| -> Result<SegPrepBatch> {
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let mut prep = SegPrepBatch {
                    sidecar_accs: HashMap::new(),
                    matched: Vec::new(),
                };
                let hands = seg.hands();
                if hands.is_empty() {
                    return Ok(prep);
                }
                let sidecar = AntifraudSidecarView::open(seg, true, true)
                    .or_else(|| AntifraudSidecarView::open(seg, true, false));
                let cancel_flag = AtomicBool::new(false);

                let mut accept_rec = |mut rec: PlayerHandRec| {
                    let Some(&slot_idx) = pid_to_idx.get(&rec.player_id) else {
                        return;
                    };
                    if has_tombstones && db.is_upload_tombstoned(rec.upload_id) {
                        return;
                    }
                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                        return;
                    };
                    if has_tombstones && db.is_upload_tombstoned(hand.upload_id) {
                        return;
                    }
                    if has_overlays {
                        overlays.apply(&mut rec);
                    }
                    if !compiled.matches_hand(hand, &rec) {
                        return;
                    }
                    let acc = prep.sidecar_accs.entry(slot_idx).or_default();
                    acc.hands += 1;
                    if hand.timestamp_utc > 0 {
                        acc.first_timestamp_utc = Some(
                            acc.first_timestamp_utc
                                .map_or(hand.timestamp_utc, |t| t.min(hand.timestamp_utc)),
                        );
                        acc.last_timestamp_utc = Some(
                            acc.last_timestamp_utc
                                .map_or(hand.timestamp_utc, |t| t.max(hand.timestamp_utc)),
                        );
                    }
                    if hand.event_count > 0 && rec_needs_fingerprint_events(&rec) {
                        let handled = sidecar.as_ref().is_some_and(|sc| {
                            try_accumulate_hand_from_sidecar(acc, sc, hand, &rec)
                        });
                        if !handled {
                            prep.matched
                                .push((rec.hand_local_idx, rec.seat_idx, slot_idx, rec));
                        }
                    }
                };

                if use_csr_multi {
                    let recs = crate::behavioral::read_multi_player_hands_polled(
                        seg,
                        &members_sorted,
                        0,
                        is_cancelled,
                        |rec, _, _| {
                            if has_tombstones && db.is_upload_tombstoned(rec.upload_id) {
                                return false;
                            }
                            hands
                                .get(rec.hand_local_idx as usize)
                                .is_some_and(|h| !(has_tombstones && db.is_upload_tombstoned(h.upload_id)))
                        },
                    )?;
                    for (idx_r, rec) in recs.into_iter().enumerate() {
                        if (idx_r & 0xFF) == 0 && is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        accept_rec(rec);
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
                                if pid_to_idx.contains_key(&rec.player_id) {
                                    accept_rec(*rec);
                                }
                            }
                        },
                    );
                    if cancelled || matches!(bulk_res, Err(pd_storage::StorageError::Cancelled)) {
                        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                    }
                    bulk_res?;
                }

                if !prep.matched.is_empty() {
                    // Sort by `(hand_local_idx, seat_idx)` so shared hands & blocks decompress ONCE!
                    prep.matched.sort_unstable_by_key(|x| (x.0, x.1));
                }
                Ok(prep)
            })
            .collect::<Result<Vec<_>>>()
    })?;

    let mut merged_accs: Vec<FingerprintAcc> = (0..n_unique)
        .map(|_| FingerprintAcc::default())
        .collect();
    let mut chunk_tasks: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut seg_matched: Vec<Vec<(u32, u8, usize, PlayerHandRec)>> =
        Vec::with_capacity(seg_preps.len());
    for (seg_idx, prep) in seg_preps.into_iter().enumerate() {
        for (slot_idx, mut acc) in prep.sidecar_accs {
            merged_accs[slot_idx].merge(&mut acc);
        }
        if !prep.matched.is_empty() {
            for (s, e, last_b) in
                split_sorted_into_block_chunks(candidate_segs[seg_idx], &prep.matched, |x| x.0)
            {
                chunk_tasks.push((seg_idx, s, e, last_b));
            }
        }
        seg_matched.push(prep.matched);
    }

    if !chunk_tasks.is_empty() {
        let next_task = std::sync::atomic::AtomicUsize::new(0);
        let pool = antifraud_pool();
        let n_workers = pool.current_num_threads().min(chunk_tasks.len()).max(1);
        if n_unique <= 32 {
            let worker_accs: Result<Vec<Vec<FingerprintAcc>>> = pool.install(|| {
                (0..n_workers)
                    .into_par_iter()
                    .map(|_| -> Result<Vec<FingerprintAcc>> {
                        let mut scratch = EventSuperchunkScratch::new();
                        let mut accs: Vec<FingerprintAcc> = (0..n_unique)
                            .map(|_| FingerprintAcc::default())
                            .collect();
                        loop {
                            let idx =
                                next_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if idx >= chunk_tasks.len() {
                                break;
                            }
                            let (seg_idx, start, end, last_b) = chunk_tasks[idx];
                            let seg = candidate_segs[seg_idx];
                            let slice = &seg_matched[seg_idx][start..end];
                            for_each_hand_events_in_chunk(
                                seg,
                                slice,
                                last_b,
                                &mut scratch,
                                is_cancelled,
                                |x| x.0,
                                |item, hand, ev_slice| {
                                    accumulate_hand_into_fingerprint_acc(
                                        &mut accs[item.2],
                                        hand,
                                        &item.3,
                                        ev_slice,
                                    );
                                },
                            )?;
                        }
                        Ok(accs)
                    })
                    .collect()
            });
            for mut accs in worker_accs? {
                for (dst, src) in merged_accs.iter_mut().zip(accs.iter_mut()) {
                    dst.merge(src);
                }
            }
        } else {
            let worker_maps: Result<Vec<HashMap<usize, Box<FingerprintAcc>>>> = pool.install(|| {
                (0..n_workers)
                    .into_par_iter()
                    .map(|_| -> Result<HashMap<usize, Box<FingerprintAcc>>> {
                        let mut scratch = EventSuperchunkScratch::new();
                        let mut accs: HashMap<usize, Box<FingerprintAcc>> = HashMap::new();
                        loop {
                            let idx =
                                next_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if idx >= chunk_tasks.len() {
                                break;
                            }
                            let (seg_idx, start, end, last_b) = chunk_tasks[idx];
                            let seg = candidate_segs[seg_idx];
                            let slice = &seg_matched[seg_idx][start..end];
                            for_each_hand_events_in_chunk(
                                seg,
                                slice,
                                last_b,
                                &mut scratch,
                                is_cancelled,
                                |x| x.0,
                                |item, hand, ev_slice| {
                                    let part = accs
                                        .entry(item.2)
                                        .or_insert_with(|| Box::new(FingerprintAcc::default()));
                                    accumulate_hand_into_fingerprint_acc(
                                        part,
                                        hand,
                                        &item.3,
                                        ev_slice,
                                    );
                                },
                            )?;
                        }
                        Ok(accs)
                    })
                    .collect()
            });
            for map in worker_maps? {
                for (slot_idx, mut acc) in map {
                    merged_accs[slot_idx].merge(&mut acc);
                }
            }
        }
    }

    let mut unique_fps: Vec<PlayerFingerprint> = Vec::with_capacity(unique_pids.len());
    for ((pid, info), acc) in unique_pids
        .into_iter()
        .zip(unique_infos.into_iter())
        .zip(merged_accs.into_iter())
    {
        let mut fp = PlayerFingerprint {
            player_id: pid,
            player_name: info.name,
            room: Room::from_u8(info.room_id).as_str().to_string(),
            ..Default::default()
        };
        let p_stats = batch_stats.get(&pid);
        for &k in &PRE_STAT_KEYS {
            let pair = p_stats
                .and_then(|m| m.get(k))
                .map_or((0, 0), |r| (r.actions, r.opps));
            fp.pre_stats.insert(k.to_string(), pair);
        }
        for &k in &POST_STAT_KEYS {
            let pair = p_stats
                .and_then(|m| m.get(k))
                .map_or((0, 0), |r| (r.actions, r.opps));
            fp.post_stats.insert(k.to_string(), pair);
        }
        acc.write_into_fingerprint(&mut fp);
        unique_fps.push(fp);
    }

    let out: Vec<PlayerFingerprint> = player_ids
        .iter()
        .map(|pid| unique_fps[pid_to_idx[pid]].clone())
        .collect();
    Ok(out)
}

fn accumulate_hand_into_fingerprint_acc(
    fp: &mut FingerprintAcc,
    hand: &HandRec,
    player: &PlayerHandRec,
    events: &[EventV2Rec],
) {
    let hero_seat = player.seat_idx;
    let bb = hand.bb_units.max(1);
    let is_hu_table = hand.n_players == 2 || (hand.flags & hand_flags::IS_HU_TABLE) != 0;
    let pos_idx: u8 = if is_hu_table {
        POS_TAG_HU
    } else {
        Position::from_u8(canonical_hero_position(hand, player)) as u8
    };
    let combo_opt = if player.hole_len == 2 {
        Card::matrix_169_index(Card(player.hole_cards[0]), Card(player.hole_cards[1]))
    } else {
        None
    };

    let saw_postflop = (player.preflop_flags
        & (pf_flags::SAW_FLOP | pf_flags::SAW_TURN | pf_flags::SAW_RIVER))
        != 0;
    let mut pre_raises = 0u8;
    let mut pre_limpers = 0u8;
    let mut hero_pre_acted = false;
    let mut hero_opened_pre = false;
    let mut street_bets = [0u8; 4];

    for ev in events {
        let st = Street::from_u8(ev.street);
        if !st.is_betting_street() {
            continue;
        }
        let act = ActionKind::from_u8(ev.action);
        if !act.is_decision() {
            continue;
        }
        let st_i = st as usize;
        let is_hero = ev.actor_seat == hero_seat;

        if st == Street::Preflop {
            if is_hero {
                let spot_idx: Option<u8> = if !hero_pre_acted && pre_raises == 0 && pre_limpers == 0
                {
                    Some(0) // "RFI"
                } else if !hero_pre_acted && pre_raises == 1 {
                    Some(1) // "DEF"
                } else if hero_opened_pre && pre_raises == 2 {
                    Some(2) // "V3B"
                } else {
                    None
                };

                // Component 2: pre_ranges `[fold, call, raise]` (flat zero-SipHash array)
                if let (Some(tag_i), Some(c169)) = (spot_idx, combo_opt) {
                    if (pos_idx as usize) < POS_TAG_COUNT {
                        match act {
                            ActionKind::Fold => fp.record_pre_range(tag_i, pos_idx, c169, 0),
                            ActionKind::Call | ActionKind::Check => {
                                fp.record_pre_range(tag_i, pos_idx, c169, 1)
                            }
                            ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => {
                                fp.record_pre_range(tag_i, pos_idx, c169, 2)
                            }
                            _ => {}
                        }
                    }
                }

                // Component 3: open_sizes (BB buckets when opening first in; non-allin only, no "ALL" duplicate)
                if spot_idx == Some(0)
                    && matches!(act, ActionKind::Raise | ActionKind::Bet | ActionKind::AllIn)
                {
                    hero_opened_pre = true;
                    if (ev.flags & (ev_flags::STRICT_ALLIN | ev_flags::EFFECTIVE_ALLIN)) == 0 {
                        let bb_cents = ((ev.total_street_bet as i128) * 100 / (bb as i128)) as i64;
                        let b_idx = open_size_bucket(bb_cents);
                        let p_i = pos_idx as usize;
                        fp.open_sizes_seen[p_i] = true;
                        fp.open_sizes[p_i][b_idx] += 1;
                    }
                }
                hero_pre_acted = true;
                if act == ActionKind::Fold
                    || (!saw_postflop && (!hero_opened_pre || pre_raises > 2))
                {
                    break;
                }
            }

            match act {
                ActionKind::Raise | ActionKind::Bet => {
                    if (ev.flags & ev_flags::INCOMPLETE_ALLIN) == 0 {
                        pre_raises = pre_raises.saturating_add(1);
                    }
                }
                ActionKind::AllIn => {
                    if ev.total_street_bet > bb && (ev.flags & ev_flags::INCOMPLETE_ALLIN) == 0 {
                        pre_raises = pre_raises.saturating_add(1);
                    } else if ev.total_street_bet <= bb {
                        pre_limpers = pre_limpers.saturating_add(1);
                    }
                }
                ActionKind::Call if pre_raises == 0 => {
                    pre_limpers = pre_limpers.saturating_add(1);
                }
                _ => {}
            }
        } else {
            if !saw_postflop {
                break;
            }
            // Postflop (Flop=1, Turn=2, River=3)
            let nb = street_bets[st_i];
            if is_hero {
                let pst = match st {
                    Street::Flop => 0usize,
                    Street::Turn => 1usize,
                    Street::River => 2usize,
                    _ => continue,
                };
                let is_bet_or_raise =
                    matches!(act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
                        && (ev.effective_amount > 0 || ev.amount > 0);
                let pot_bp = if is_bet_or_raise {
                    let num = if ev.effective_amount > 0 {
                        ev.effective_amount
                    } else {
                        ev.amount
                    };
                    ratio_bp(num, ev.pot_before)
                } else {
                    None
                };

                // Component 5: post_sizes (exclude strict & effective all-ins)
                if let Some(bp) = pot_bp {
                    if (ev.flags & (ev_flags::STRICT_ALLIN | ev_flags::EFFECTIVE_ALLIN)) == 0 {
                        let b_idx = post_size_bucket(bp);
                        let role_i = if nb == 0 { 0usize } else { 1usize };
                        fp.post_sizes_seen[pst][role_i] = true;
                        fp.post_sizes[pst][role_i][b_idx] += 1;
                    }
                }

                // Component 6: post_by_hand (6 categories x street x spot -> action/sizing vector)
                let raw_cls = match st {
                    Street::Flop => player.flop_hand_class,
                    Street::Turn => player.turn_hand_class,
                    Street::River => player.river_hand_class,
                    _ => 0,
                };
                if let Some(cat) = decode_postflop_cat(raw_cls) {
                    let cat_i = cat as usize;
                    let ip_i = if (ev.flags & ev_flags::IS_IP_ALL) != 0 {
                        0usize
                    } else if (ev.flags & ev_flags::IS_OOP_ALL) != 0 {
                        1usize
                    } else {
                        2usize
                    };
                    if nb == 0 {
                        // First bet spot: [check, small(<45%), med(45-80%), large(80%+)]
                        fp.post_by_hand_bet_seen[pst][ip_i][cat_i] = true;
                        let cell = &mut fp.post_by_hand_bet[pst][ip_i][cat_i];
                        if matches!(act, ActionKind::Check) {
                            cell[0] += 1;
                        } else if let Some(bp) = pot_bp {
                            if bp < 4500 {
                                cell[1] += 1;
                            } else if bp < 8000 {
                                cell[2] += 1;
                            } else {
                                cell[3] += 1;
                            }
                        }
                    } else {
                        // Response facing bet/raise: [fold, call, raise]
                        fp.post_by_hand_resp_seen[pst][ip_i][cat_i] = true;
                        let cell = &mut fp.post_by_hand_resp[pst][ip_i][cat_i];
                        match act {
                            ActionKind::Fold => cell[0] += 1,
                            ActionKind::Call => cell[1] += 1,
                            ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => cell[2] += 1,
                            _ => {}
                        }
                    }
                }
                if act == ActionKind::Fold {
                    break;
                }
            }
            if matches!(act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn) {
                street_bets[st_i] = street_bets[st_i].saturating_add(1);
            }
        }
    }

    let _ = pf_flags::VPIP;
}

/// Compare two `(actions, opps)` stat maps using both weighted L1/cosine distance and 2x2 Chi-squared.
fn compare_stat_component(
    name: &str,
    a: &BTreeMap<String, (u64, u64)>,
    b: &BTreeMap<String, (u64, u64)>,
    min_opps: u64,
    p_threshold: f64,
) -> ComponentSimilarity {
    let mut diffs = Vec::new();
    let mut chi2 = 0.0f64;
    let mut df = 0usize;
    let mut sample_a = 0u64;
    let mut sample_b = 0u64;

    for (k, &(act_a, opp_a)) in a {
        let Some(&(act_b, opp_b)) = b.get(k) else {
            continue;
        };
        if opp_a < min_opps || opp_b < min_opps {
            continue;
        }
        let pa = (act_a as f64) / (opp_a as f64);
        let pb = (act_b as f64) / (opp_b as f64);
        diffs.push((pa - pb).abs());
        sample_a += opp_a;
        sample_b += opp_b;

        let n_tot = opp_a + opp_b;
        let tot_act = act_a + act_b;
        let tot_miss = n_tot.saturating_sub(tot_act);
        if tot_act > 0 && tot_miss > 0 {
            let ea1 = (opp_a as f64) * (tot_act as f64) / (n_tot as f64);
            let ea0 = (opp_a as f64) * (tot_miss as f64) / (n_tot as f64);
            let eb1 = (opp_b as f64) * (tot_act as f64) / (n_tot as f64);
            let eb0 = (opp_b as f64) * (tot_miss as f64) / (n_tot as f64);
            let ma = opp_a.saturating_sub(act_a) as f64;
            let mb = opp_b.saturating_sub(act_b) as f64;
            chi2 += ((act_a as f64 - ea1).powi(2) / ea1)
                + ((ma - ea0).powi(2) / ea0)
                + ((act_b as f64 - eb1).powi(2) / eb1)
                + ((mb - eb0).powi(2) / eb0);
            df += 1;
        }
    }

    if diffs.is_empty() {
        return ComponentSimilarity {
            component: name.to_string(),
            similarity: None,
            distance: None,
            chi2: None,
            df: 0,
            p_value: None,
            cells_used: 0,
            sample_a: 0,
            sample_b: 0,
            compatible: None,
        };
    }

    let mean_abs_diff = diffs.iter().sum::<f64>() / (diffs.len() as f64);
    // Smooth bounded similarity in [0, 1]: 0 diff -> 1.0, 0.25 (25pp) diff -> ~0.37
    let sim = (-4.0 * mean_abs_diff).exp().clamp(0.0, 1.0);
    let p_val = if df > 0 { Some(chi2_sf(chi2, df)) } else { None };
    ComponentSimilarity {
        component: name.to_string(),
        similarity: Some(sim),
        distance: Some(mean_abs_diff),
        chi2: if df > 0 { Some(chi2) } else { None },
        df,
        p_value: p_val,
        cells_used: diffs.len(),
        sample_a,
        sample_b,
        compatible: p_val.map(|p| p >= p_threshold),
    }
}

/// Jensen-Shannon divergence (base-2, bounded `[0, 1]`) between two discrete count histograms.
fn jensen_shannon_divergence(a: &[u64], b: &[u64]) -> f64 {
    let ta = a.iter().sum::<u64>() as f64;
    let tb = b.iter().sum::<u64>() as f64;
    if ta <= 0.0 || tb <= 0.0 {
        return 1.0;
    }
    let mut jsd = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let p = (x as f64) / ta;
        let q = (y as f64) / tb;
        let m = 0.5 * (p + q);
        if p > 0.0 {
            jsd += 0.5 * p * (p / m).log2();
        }
        if q > 0.0 {
            jsd += 0.5 * q * (q / m).log2();
        }
    }
    jsd.clamp(0.0, 1.0)
}

/// Compare two cell-map components (`pre_ranges`, `open_sizes`, `post_sizes`, `post_by_hand`)
/// using BOTH mean JSD distance and exact Pearson Chi-squared mixed-cell test.
fn compare_cell_component(
    name: &str,
    a: &BTreeMap<String, Vec<u64>>,
    b: &BTreeMap<String, Vec<u64>>,
    cfg: &SimilarityConfig,
    restrict_mixed: bool,
) -> ComponentSimilarity {
    let max_share = if restrict_mixed {
        cfg.max_dominant_share
    } else {
        1.0
    };
    let test = chi2_mixed_cells(a, b, cfg.min_cell_n, max_share, cfg.min_df, cfg.p_threshold);

    // Compute sample-weighted mean JSD across all shared cells meeting min_cell_n
    let mut jsd_w_sum = 0.0f64;
    let mut w_sum = 0.0f64;
    let mut shared_cells = 0usize;
    let mut sa = 0u64;
    let mut sb = 0u64;
    for (k, va) in a {
        let Some(vb) = b.get(k) else {
            continue;
        };
        if va.len() != vb.len() {
            continue;
        }
        let ta: u64 = va.iter().sum();
        let tb: u64 = vb.iter().sum();
        if ta < cfg.min_cell_n || tb < cfg.min_cell_n {
            continue;
        }
        if restrict_mixed {
            let max_c = va
                .iter()
                .zip(vb.iter())
                .map(|(&x, &y)| x + y)
                .max()
                .unwrap_or(0);
            if (max_c as f64) / ((ta + tb) as f64) > cfg.max_dominant_share {
                continue;
            }
        }
        let jsd = jensen_shannon_divergence(va, vb);
        let w = (ta.min(tb)) as f64;
        jsd_w_sum += jsd * w;
        w_sum += w;
        shared_cells += 1;
        sa += ta;
        sb += tb;
    }

    if shared_cells == 0 {
        return ComponentSimilarity {
            component: name.to_string(),
            similarity: None,
            distance: None,
            chi2: None,
            df: 0,
            p_value: None,
            cells_used: 0,
            sample_a: 0,
            sample_b: 0,
            compatible: None,
        };
    }

    let mean_jsd = jsd_w_sum / w_sum;
    let sim = (1.0 - mean_jsd.sqrt()).clamp(0.0, 1.0);
    ComponentSimilarity {
        component: name.to_string(),
        similarity: Some(sim),
        distance: Some(mean_jsd),
        chi2: test.chi2,
        df: test.df,
        p_value: test.p_value,
        cells_used: shared_cells,
        sample_a: sa,
        sample_b: sb,
        compatible: test.compatible,
    }
}

/// Compute complete 6-component pairwise similarity between two player fingerprints.
pub fn compare_players(
    a: &PlayerFingerprint,
    b: &PlayerFingerprint,
    cfg: &SimilarityConfig,
) -> PairwiseSimilarityReport {
    let c_pre_stats = compare_stat_component(
        "pre_stats",
        &a.pre_stats,
        &b.pre_stats,
        cfg.min_stat_opps,
        cfg.p_threshold,
    );
    let c_pre_ranges = compare_cell_component("pre_ranges", &a.pre_ranges, &b.pre_ranges, cfg, true);
    let c_open_sizes =
        compare_cell_component("open_sizes", &a.open_sizes, &b.open_sizes, cfg, false);
    let c_post_stats = compare_stat_component(
        "post_stats",
        &a.post_stats,
        &b.post_stats,
        cfg.min_stat_opps,
        cfg.p_threshold,
    );
    let c_post_sizes =
        compare_cell_component("post_sizes", &a.post_sizes, &b.post_sizes, cfg, false);
    let c_post_by_hand =
        compare_cell_component("post_by_hand", &a.post_by_hand, &b.post_by_hand, cfg, true);

    let components = vec![
        c_pre_stats,
        c_pre_ranges,
        c_open_sizes,
        c_post_stats,
        c_post_sizes,
        c_post_by_hand,
    ];

    let (composite_similarity, available_components, component_summary) =
        summarize_similarity_components(&components, &cfg.weights);

    PairwiseSimilarityReport {
        player_a_id: a.player_id,
        player_a_name: a.player_name.clone(),
        player_a_hands: a.hands,
        player_b_id: b.player_id,
        player_b_name: b.player_name.clone(),
        player_b_hands: b.hands,
        components,
        composite_similarity,
        available_components,
        component_summary,
        preset: None,
        spin_blast_a: None,
        spin_blast_b: None,
    }
}

fn summarize_similarity_components(
    components: &[ComponentSimilarity],
    weights: &[f64],
) -> (Option<f64>, usize, HonestSummary) {
    let mut w_total = 0.0f64;
    let mut sim_weighted = 0.0f64;
    let mut raw_sims = Vec::new();
    for (idx, comp) in components.iter().enumerate() {
        let w = weights.get(idx).copied().unwrap_or(2.0);
        if let Some(s) = comp.similarity {
            raw_sims.push(s);
            if w > 0.0 {
                sim_weighted += s * w;
                w_total += w;
            }
        }
    }
    let composite = if w_total > 0.0 {
        Some((sim_weighted / w_total).clamp(0.0, 1.0))
    } else {
        None
    };
    (composite, raw_sims.len(), HonestSummary::from_slice(&raw_sims))
}

/// Convenience helper: extract fingerprints and run 6-component pairwise similarity directly from `.pddb`.
/// When `cfg.preset` is `"spin_blast"`, also builds 1-bb Spin/BLAST profiles and appends `spin_blast_1bb`.
pub fn compare_players_in_db(
    db: &Database,
    player_a_id: u64,
    player_b_id: u64,
    query: &QueryFilter,
    cfg: &SimilarityConfig,
) -> Result<PairwiseSimilarityReport> {
    let fp_a = extract_player_fingerprint(db, player_a_id, query)?;
    let fp_b = extract_player_fingerprint(db, player_b_id, query)?;
    let mut rep = compare_players(&fp_a, &fp_b, cfg);
    if cfg
        .preset
        .as_deref()
        .is_some_and(|p| p.eq_ignore_ascii_case("spin_blast"))
    {
        let sb_cfg = SpinBlastConfig {
            min_cell_n: cfg.min_cell_n,
            query: query.clone(),
            ..Default::default()
        };
        let sb_a = build_spin_blast_profile(db, player_a_id, &sb_cfg)?;
        let sb_b = build_spin_blast_profile(db, player_b_id, &sb_cfg)?;
        let c_spin = compare_cell_component(
            "spin_blast_1bb",
            &sb_a.action_cells,
            &sb_b.action_cells,
            cfg,
            true,
        );
        rep.components.push(c_spin);
        let weights = [
            cfg.weights[0],
            cfg.weights[1],
            cfg.weights[2],
            cfg.weights[3],
            cfg.weights[4],
            cfg.weights[5],
            2.0,
        ];
        let (comp_sim, avail, summary) =
            summarize_similarity_components(&rep.components, &weights);
        rep.composite_similarity = comp_sim;
        rep.available_components = avail;
        rep.component_summary = summary;
        rep.preset = Some("spin_blast".to_string());
        rep.spin_blast_a = Some(sb_a);
        rep.spin_blast_b = Some(sb_b);
    }
    Ok(rep)
}

// ============================================================================
// Exact Multivariate Hypergeometric `thinning_null` Control Test
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ThinningModule {
    PreRanges,
    OpenSizes,
    PostSizes,
    PostByHand,
}

impl ThinningModule {
    fn cells<'a>(self, fp: &'a PlayerFingerprint) -> &'a BTreeMap<String, Vec<u64>> {
        match self {
            Self::PreRanges => &fp.pre_ranges,
            Self::OpenSizes => &fp.open_sizes,
            Self::PostSizes => &fp.post_sizes,
            Self::PostByHand => &fp.post_by_hand,
        }
    }

    fn restrict_mixed(self) -> bool {
        matches!(self, Self::PreRanges | Self::PostByHand)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ThinningConfig {
    pub min_cell_n: u64,
    pub max_dominant_share: f64,
    pub min_df: usize,
    pub p_threshold: f64,
    /// Deterministic PRNG seed for zero-drift hypergeometric thinning.
    pub seed: u64,
}

impl Default for ThinningConfig {
    fn default() -> Self {
        Self {
            min_cell_n: 5,
            max_dominant_share: 0.85,
            min_df: 15,
            p_threshold: 0.01,
            seed: 5,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThinningNullReport {
    pub target_player_id: u64,
    pub target_player_name: String,
    pub module: ThinningModule,
    pub references_count: usize,
    pub observed_links: usize,
    pub controls_tested: usize,
    /// Number of thinned controls achieving `>= max(1, observed_links)` links.
    pub controls_ge_observed: usize,
    /// Number of thinned controls achieving at least 1 link.
    pub controls_with_any_link: usize,
    /// Honest empirical rate `(controls_ge_observed + 1) / (controls_tested + 1)` (`None` if 0 controls).
    pub empirical_p_value: Option<f64>,
    /// Honest Mean / Sum / n / Min..Max / sigma of null link counts across thinned controls (NO medians).
    pub null_links_summary: HonestSummary,
}

/// Thin a control player's cell counts without replacement down to the EXACT sample size per cell of `like_target`.
pub fn thin_cells_to_match(
    rng: &mut SplitMix64,
    control: &BTreeMap<String, Vec<u64>>,
    like_target: &BTreeMap<String, Vec<u64>>,
) -> BTreeMap<String, Vec<u64>> {
    let mut out = BTreeMap::new();
    for (key, target_counts) in like_target {
        let Some(ctrl_counts) = control.get(key) else {
            continue;
        };
        if ctrl_counts.len() != target_counts.len() {
            continue;
        }
        let target_n: u64 = target_counts.iter().sum();
        let ctrl_n: u64 = ctrl_counts.iter().sum();
        if target_n == 0 || ctrl_n == 0 {
            continue;
        }
        if ctrl_n <= target_n {
            out.insert(key.clone(), ctrl_counts.clone());
        } else {
            let thinned = sample_multivariate_hypergeometric(rng, ctrl_counts, target_n);
            out.insert(key.clone(), thinned);
        }
    }
    out
}

fn count_compatible_links(
    cells: &BTreeMap<String, Vec<u64>>,
    refs: &[&BTreeMap<String, Vec<u64>>],
    cfg: &ThinningConfig,
    restrict_mixed: bool,
) -> usize {
    let max_share = if restrict_mixed {
        cfg.max_dominant_share
    } else {
        1.0
    };
    let mut k = 0usize;
    for r in refs {
        let test = chi2_mixed_cells(cells, r, cfg.min_cell_n, max_share, cfg.min_df, cfg.p_threshold);
        if test.compatible == Some(true) {
            k += 1;
        }
    }
    k
}

/// Run the exact `thinning_null` control calibration test against reference & control player sets.
///
/// Answers: "If benign control players are thinned without replacement down to the EXACT cell sample
/// sizes of `target`, how often do they accidentally match as many `references`?"
pub fn thinning_null_test(
    target: &PlayerFingerprint,
    references: &[&PlayerFingerprint],
    controls: &[&PlayerFingerprint],
    module: ThinningModule,
    cfg: &ThinningConfig,
) -> ThinningNullReport {
    let target_cells = module.cells(target);
    let restrict = module.restrict_mixed();
    let ref_cells: Vec<&BTreeMap<String, Vec<u64>>> = references
        .iter()
        .filter(|r| r.player_id != target.player_id)
        .map(|r| module.cells(r))
        .collect();

    let observed_links = count_compatible_links(target_cells, &ref_cells, cfg, restrict);

    let eligible_controls: Vec<(usize, &PlayerFingerprint)> = controls
        .iter()
        .copied()
        .filter(|c| c.player_id != target.player_id)
        .enumerate()
        .collect();

    let null_counts_u: Vec<usize> = antifraud_pool().install(|| {
        eligible_controls
            .par_iter()
            .map(|&(idx, ctrl)| {
                let mut rng = SplitMix64::new(cfg.seed.wrapping_add((idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)));
                let thinned = thin_cells_to_match(&mut rng, module.cells(ctrl), target_cells);
                count_compatible_links(&thinned, &ref_cells, cfg, restrict)
            })
            .collect()
    });

    let threshold = observed_links.max(1);
    let mut null_counts: Vec<f64> = Vec::with_capacity(null_counts_u.len());
    let mut ge_obs = 0usize;
    let mut any_link = 0usize;
    for k in null_counts_u {
        if k >= threshold {
            ge_obs += 1;
        }
        if k >= 1 {
            any_link += 1;
        }
        null_counts.push(k as f64);
    }

    let n_ctrl = null_counts.len();
    let empirical_p_value = if n_ctrl > 0 {
        Some(((ge_obs + 1) as f64) / ((n_ctrl + 1) as f64))
    } else {
        None
    };

    ThinningNullReport {
        target_player_id: target.player_id,
        target_player_name: target.player_name.clone(),
        module,
        references_count: ref_cells.len(),
        observed_links,
        controls_tested: n_ctrl,
        controls_ge_observed: ge_obs,
        controls_with_any_link: any_link,
        empirical_p_value,
        null_links_summary: HonestSummary::from_slice(&null_counts),
    }
}

#[cfg(test)]
mod ws4_parity_tests {
    use super::*;
    use pd_model::{
        canonicalize_and_verify, BoardSet, Currency, GameFormat, GameType, HoleCards, RawEvent,
        RawParsedHand, RawSeat, UNIT_SCALE,
    };

    fn mk_sim_hand(
        hid: &str,
        ts: i64,
        p1: &str,
        p2: &str,
        p3: Option<&str>,
        raise_bb: i64,
    ) -> pd_model::CanonicalHand {
        let bb = 100 * UNIT_SCALE;
        let mut seats = vec![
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
                hole_cards: HoleCards::parse_tokens("Qh Jh"),
                showed_hand: true,
                mucked_hand: false,
            },
        ];
        let mut events = Vec::new();
        if let Some(p3_name) = p3 {
            seats.push(RawSeat {
                seat_no: 3,
                player_name: p3_name.to_string(),
                starting_stack: 100 * bb,
                bounty: 0,
                is_hero: false,
                is_sitting_out: false,
                hole_cards: HoleCards::EMPTY,
                showed_hand: false,
                mucked_hand: false,
            });
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2));
            events.push(RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb));
            events.push(RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: raise_bb * bb,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            });
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Call, raise_bb * bb - bb / 2));
            events.push(RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0));
        } else {
            events.push(RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2));
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb));
            events.push(RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: raise_bb * bb,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            });
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Call, (raise_bb - 1) * bb));
        }
        events.push(RawEvent::simple(2, Street::Flop, ActionKind::Check, 0));
        events.push(RawEvent::simple(1, Street::Flop, ActionKind::Bet, 3 * bb));
        events.push(RawEvent::simple(2, Street::Flop, ActionKind::Call, 3 * bb));
        events.push(RawEvent::simple(2, Street::Turn, ActionKind::Check, 0));
        events.push(RawEvent::simple(1, Street::Turn, ActionKind::Bet, 6 * bb));
        events.push(RawEvent::simple(2, Street::Turn, ActionKind::Call, 6 * bb));
        events.push(RawEvent::simple(2, Street::River, ActionKind::Check, 0));
        events.push(RawEvent::simple(1, Street::River, ActionKind::Check, 0));
        let pot = if p3.is_some() {
            (2 * raise_bb + 1 + 6 + 12) * bb
        } else {
            (2 * raise_bb + 6 + 12) * bb
        };
        events.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, pot));

        let mut bs = BoardSet::EMPTY;
        for (i, tok) in ["Ah", "Kd", "4c", "8s", "2d"].iter().enumerate() {
            bs.boards[0][i] = Card::parse(tok).unwrap();
        }
        bs.lens[0] = 5;
        bs.num_boards = 1;

        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: hid.to_string(),
            tournament_id: None,
            table_name: "S1".to_string(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: if p3.is_some() { 6 } else { 2 },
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
    fn ws4_extract_fingerprints_batch_exact_parity_with_single() {
        let dir = std::env::temp_dir().join(format!(
            "pd_af_ws4_sim_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        for s in 0..2 {
            let mut hands = Vec::new();
            for i in 0..10 {
                let hu = i % 2 == 0;
                hands.push(mk_sim_hand(
                    &format!("sim_{s}_{i}"),
                    1_750_100_000 + s * 10_000 + i * 60,
                    "P_Alpha",
                    "P_Beta",
                    if hu { None } else { Some("P_Gamma") },
                    if i % 3 == 0 { 2 } else { 3 },
                ));
            }
            db.ingest_hands(&format!("sim{s}.txt"), hands, vec![]).unwrap();
        }

        let id_a = db.resolve_player_id(Room::PokerStars, "P_Alpha").unwrap().unwrap();
        let id_b = db.resolve_player_id(Room::PokerStars, "P_Beta").unwrap().unwrap();
        let id_g = db.resolve_player_id(Room::PokerStars, "P_Gamma").unwrap().unwrap();

        let query = QueryFilter::new();
        // Include duplicate ID to test order & deduplication preservation
        let ids = [id_a, id_b, id_g, id_a];
        let batched = extract_fingerprints_batch(&db, &ids, &query).unwrap();
        assert_eq!(batched.len(), ids.len());

        for (got, &pid) in batched.iter().zip(ids.iter()) {
            let single = extract_player_fingerprint(&db, pid, &query).unwrap();
            assert_eq!(got.player_id, single.player_id);
            assert_eq!(got.player_name, single.player_name);
            assert_eq!(got.room, single.room);
            assert_eq!(got.hands, single.hands);
            assert_eq!(got.first_timestamp_utc, single.first_timestamp_utc);
            assert_eq!(got.last_timestamp_utc, single.last_timestamp_utc);
            assert_eq!(got.pre_stats, single.pre_stats);
            assert_eq!(got.post_stats, single.post_stats);
            assert_eq!(got.pre_ranges, single.pre_ranges);
            assert_eq!(got.open_sizes, single.open_sizes);
            assert_eq!(got.post_sizes, single.post_sizes);
            assert_eq!(got.post_by_hand, single.post_by_hand);
        }

        // Also test filtered query where P_Gamma has 0 matching hands (HU only)
        let mut hu_filter = QueryFilter::new();
        hu_filter.max_players = Some(2);
        let batched_hu = extract_fingerprints_batch(&db, &[id_a, id_g], &hu_filter).unwrap();
        for (got, &pid) in batched_hu.iter().zip([id_a, id_g].iter()) {
            let single = extract_player_fingerprint(&db, pid, &hu_filter).unwrap();
            assert_eq!(got.hands, single.hands);
            assert_eq!(got.pre_stats, single.pre_stats);
            assert_eq!(got.post_stats, single.post_stats);
            assert_eq!(got.pre_ranges, single.pre_ranges);
            assert_eq!(got.open_sizes, single.open_sizes);
            assert_eq!(got.post_sizes, single.post_sizes);
            assert_eq!(got.post_by_hand, single.post_by_hand);
        }

        // Also test sparse batch path (`total_est_hands * 16 < total_db_player_hands`)
        // by ingesting background hands for unrelated players and comparing against single extraction.
        let mut bg = Vec::new();
        for i in 0..80 {
            bg.push(mk_sim_hand(
                &format!("bg_{i}"),
                1_750_300_000 + i * 60,
                &format!("BgA_{}", i % 5),
                &format!("BgB_{}", i % 5),
                Some(&format!("BgC_{}", i % 5)),
                3,
            ));
        }
        db.ingest_hands("sim_bg.txt", bg, vec![]).unwrap();
        let batched_sparse =
            extract_fingerprints_batch(&db, &[id_g, id_a], &QueryFilter::new()).unwrap();
        for (got, &pid) in batched_sparse.iter().zip([id_g, id_a].iter()) {
            let single = extract_player_fingerprint(&db, pid, &QueryFilter::new()).unwrap();
            assert_eq!(got.hands, single.hands);
            assert_eq!(got.pre_stats, single.pre_stats);
            assert_eq!(got.post_stats, single.post_stats);
            assert_eq!(got.pre_ranges, single.pre_ranges);
            assert_eq!(got.open_sizes, single.open_sizes);
            assert_eq!(got.post_sizes, single.post_sizes);
            assert_eq!(got.post_by_hand, single.post_by_hand);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws4_w25_fingerprint_zero_event_skip_and_flat_pre_ranges_parity() {
        use pd_model::{
            canonicalize_and_verify, ActionKind, BoardSet, Card, Currency, GameFormat, GameType,
            HoleCards, RawEvent, RawParsedHand, RawSeat, Street,
        };
        let dir = std::env::temp_dir().join(format!(
            "pd_af_w25_sim_skip_flat_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut db = Database::open_or_create(&dir).unwrap();

        // Build hands covering:
        // (a) HeroCards with hole cards folding RFI (tests flat `pre_ranges` + early break on Fold)
        // (b) OppNoCards without hole cards folding preflop (`rec_needs_fingerprint_events == false`)
        // (c) BB_WALK hand (everyone folds to BB -> `BB_WALK` zero-event skip)
        let mk_fold_hand = |id: &str, ts: i64, sb_folds: bool| {
            let mut events = vec![
                RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::PostSb,
                    amount: 5_000,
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
                    amount: 10_000,
                    is_raise_to: false,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                // Seat 3 (BTN / OppNoCards) folds preflop without hole cards -> !VPIP && !SAW_FLOP!
                RawEvent {
                    actor_seat: 3,
                    street: Street::Preflop,
                    action: ActionKind::Fold,
                    amount: 0,
                    is_raise_to: false,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
            ];
            let total_pot = if sb_folds {
                events.push(RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::Fold,
                    amount: 0,
                    is_raise_to: false,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
                events.push(RawEvent {
                    actor_seat: 2,
                    street: Street::Preflop,
                    action: ActionKind::UncalledReturn,
                    amount: 5_000,
                    is_raise_to: false,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
                events.push(RawEvent {
                    actor_seat: 2,
                    street: Street::Showdown,
                    action: ActionKind::Collect,
                    amount: 10_000,
                    is_raise_to: false,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
                10_000
            } else {
                events.push(RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: 25_000,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
                events.push(RawEvent {
                    actor_seat: 2,
                    street: Street::Preflop,
                    action: ActionKind::Fold,
                    amount: 0,
                    is_raise_to: false,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
                events.push(RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::UncalledReturn,
                    amount: 15_000,
                    is_raise_to: false,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
                events.push(RawEvent {
                    actor_seat: 1,
                    street: Street::Showdown,
                    action: ActionKind::Collect,
                    amount: 20_000,
                    is_raise_to: false,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
                20_000
            };

            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: id.into(),
                tournament_id: None,
                table_name: "T_Skip".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 3,
                button_seat: 3,
                timestamp_utc: ts,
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
                total_pot_reported: Some(total_pot),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                buyin_currency: Currency::Chips,
                buyin_known: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "HeroCards".into(),
                        starting_stack: 1_000_000,
                        bounty: 0,
                        hole_cards: HoleCards::from_slice(&[
                            Card::parse("Ah").unwrap(),
                            Card::parse("Kh").unwrap(),
                        ]),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "WalkBB".into(),
                        starting_stack: 1_000_000,
                        bounty: 0,
                        hole_cards: HoleCards::from_slice(&[
                            Card::parse("7c").unwrap(),
                            Card::parse("2d").unwrap(),
                        ]),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 3,
                        player_name: "OppNoCards".into(),
                        starting_stack: 1_000_000,
                        bounty: 0,
                        hole_cards: HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events,
                boards: BoardSet::EMPTY,
                raw_text: format!("Hand #{id}"),
            };
            canonicalize_and_verify(raw, 1, 1).unwrap()
        };

        let mut hands = Vec::new();
        for i in 0..20i64 {
            hands.push(mk_fold_hand(
                &format!("skip_{i}"),
                1_756_000_000 + i * 60,
                i % 2 == 0,
            ));
        }
        db.ingest_hands("skip_test.txt", hands, vec![]).unwrap();

        let id_hero = db
            .resolve_player_id(Room::PokerStars, "HeroCards")
            .unwrap()
            .unwrap();
        let id_bb = db
            .resolve_player_id(Room::PokerStars, "WalkBB")
            .unwrap()
            .unwrap();
        let id_opp = db
            .resolve_player_id(Room::PokerStars, "OppNoCards")
            .unwrap()
            .unwrap();

        let q = QueryFilter::new();
        let batch = extract_fingerprints_batch(&db, &[id_hero, id_bb, id_opp], &q).unwrap();
        for (got, &pid) in batch.iter().zip([id_hero, id_bb, id_opp].iter()) {
            let single = extract_player_fingerprint(&db, pid, &q).unwrap();
            assert_eq!(got.hands, single.hands);
            assert_eq!(got.pre_stats, single.pre_stats);
            assert_eq!(got.post_stats, single.post_stats);
            assert_eq!(got.pre_ranges, single.pre_ranges);
            assert_eq!(got.open_sizes, single.open_sizes);
            assert_eq!(got.post_sizes, single.post_sizes);
            assert_eq!(got.post_by_hand, single.post_by_hand);
        }

        // Verify exact flat `pre_ranges` counts:
        // HeroCards (SB, AKs = combo 1): 10 RFI folds + 10 RFI raises => [10, 0, 10]!
        let hero_fp = &batch[0];
        assert_eq!(hero_fp.hands, 20);
        assert_eq!(
            hero_fp.pre_ranges.get("RFI:SB:1").map(Vec::as_slice),
            Some([10u64, 0, 10].as_slice())
        );
        // WalkBB (BB, 72o): 10 walks (skipped!) + 10 DEF folds vs SB open!
        let bb_fp = &batch[1];
        assert_eq!(bb_fp.hands, 20);
        let c72o = Card::matrix_169_index(Card::parse("7c").unwrap(), Card::parse("2d").unwrap())
            .unwrap();
        assert_eq!(
            bb_fp
                .pre_ranges
                .get(&format!("DEF:BB:{c72o}"))
                .map(Vec::as_slice),
            Some([10u64, 0, 0].as_slice())
        );
        // OppNoCards (BTN, no hole cards, all folds): 20 hands, 0 pre_ranges/open_sizes/post_sizes!
        let opp_fp = &batch[2];
        assert_eq!(opp_fp.hands, 20);
        assert!(opp_fp.pre_ranges.is_empty());
        assert!(opp_fp.open_sizes.is_empty());
        assert!(opp_fp.post_sizes.is_empty());

        // Wave 4 Cold == Lean == Full sidecar bit-exact parity across single & batch extraction!
        // Add rich multi-street hands with flop/turn/river bets, raises, calls, and folds.
        let mut rich = Vec::new();
        for i in 0..15i64 {
            rich.push(mk_sim_hand(
                &format!("rich_{i}"),
                1_757_000_000 + i * 60,
                "HeroCards",
                "WalkBB",
                if i % 2 == 0 { Some("OppNoCards") } else { None },
                if i % 3 == 0 { 2 } else { 3 },
            ));
        }
        db.ingest_hands("rich_w4.txt", rich, vec![]).unwrap();

        let cold_batch = extract_fingerprints_batch(&db, &[id_hero, id_bb, id_opp], &q).unwrap();
        let cold_single = extract_player_fingerprint(&db, id_hero, &q).unwrap();

        // Lean sidecars (`decisions_hot` + `decisions_ev` + `decisions_lines`)
        pd_stats::ensure_decisions_sidecars(&db).unwrap();
        let lean_batch = extract_fingerprints_batch(&db, &[id_hero, id_bb, id_opp], &q).unwrap();
        let lean_single = extract_player_fingerprint(&db, id_hero, &q).unwrap();
        for (got, exp) in lean_batch.iter().zip(cold_batch.iter()) {
            assert_eq!(got.hands, exp.hands);
            assert_eq!(got.pre_stats, exp.pre_stats);
            assert_eq!(got.post_stats, exp.post_stats);
            assert_eq!(got.pre_ranges, exp.pre_ranges);
            assert_eq!(got.open_sizes, exp.open_sizes);
            assert_eq!(got.post_sizes, exp.post_sizes);
            assert_eq!(got.post_by_hand, exp.post_by_hand);
        }
        assert_eq!(lean_single.pre_ranges, cold_single.pre_ranges);
        assert_eq!(lean_single.open_sizes, cold_single.open_sizes);
        assert_eq!(lean_single.post_sizes, cold_single.post_sizes);
        assert_eq!(lean_single.post_by_hand, cold_single.post_by_hand);

        // Full sidecars (+ `decisions_num.bin` -> 0 `events.zst`!)
        let cancel = AtomicBool::new(false);
        for seg in db.segments() {
            pd_stats::decisions_sidecar::build_segment_decisions_sidecar(
                seg,
                true,
                &cancel,
                &|| false,
            )
            .unwrap();
        }
        let full_batch = extract_fingerprints_batch(&db, &[id_hero, id_bb, id_opp], &q).unwrap();
        let full_single = extract_player_fingerprint(&db, id_hero, &q).unwrap();
        for (got, exp) in full_batch.iter().zip(cold_batch.iter()) {
            assert_eq!(got.hands, exp.hands);
            assert_eq!(got.pre_stats, exp.pre_stats);
            assert_eq!(got.post_stats, exp.post_stats);
            assert_eq!(got.pre_ranges, exp.pre_ranges);
            assert_eq!(got.open_sizes, exp.open_sizes);
            assert_eq!(got.post_sizes, exp.post_sizes);
            assert_eq!(got.post_by_hand, exp.post_by_hand);
        }
        assert_eq!(full_single.pre_ranges, cold_single.pre_ranges);
        assert_eq!(full_single.open_sizes, cold_single.open_sizes);
        assert_eq!(full_single.post_sizes, cold_single.post_sizes);
        assert_eq!(full_single.post_by_hand, cold_single.post_by_hand);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
