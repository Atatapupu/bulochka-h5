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
use pd_stats::{canonical_hero_position, default_registry, QueryFilter, StatEngine, Subject};
use pd_storage::Database;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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

    // Lock-free, bounded-RAM parallel ephemeral scan over segments touching `player_id`
    // (0 OnceLock RAM retention, single compiled QueryFilter, sequential 256-hand event blocks).
    let compiled = query.compile(&Subject::player(player_id));
    let overlays = db.card_overlay_view();
    let has_overlays = db.has_overlays();

    let candidate_segs: Vec<&pd_storage::SegmentReader> = db
        .segments()
        .iter()
        .filter(|seg| {
            let hdr = seg.header();
            if hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
                return false;
            }
            compiled.segment_may_match(hdr) && seg.player_csr_entry(player_id).is_some()
        })
        .collect();

    let partials: Vec<PlayerFingerprint> = antifraud_pool().install(|| {
        candidate_segs
            .par_iter()
            .map(|seg| -> Result<PlayerFingerprint> {
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let mut part = PlayerFingerprint::default();
                let mut recs = db.read_player_hands_checked(seg, player_id)?;
                if recs.is_empty() {
                    return Ok(part);
                }
                recs.sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
                let hands = seg.hands();
                let is_v2 = seg.is_v2();
                if !is_v2 {
                    seg.ensure_events_binding_valid()?;
                }
                let mut cur_blk: Option<(usize, u64, Vec<EventV2Rec>)> = None;

                for (rec_idx, mut rec) in recs.into_iter().enumerate() {
                    if (rec_idx & 0xFF) == 0 && is_cancelled() {
                        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                    }
                    if db.is_upload_tombstoned(rec.upload_id) {
                        continue;
                    }
                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                        continue;
                    };
                    if db.is_upload_tombstoned(hand.upload_id) {
                        continue;
                    }
                    if has_overlays {
                        overlays.apply(&mut rec);
                    }
                    if !compiled.matches_hand(hand, &rec) {
                        continue;
                    }
                    let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                        &[]
                    } else if !is_v2 {
                        seg.try_hand_events_v1(hand)?
                    } else {
                        let b_idx = seg.event_block_for_hand_idx(rec.hand_local_idx);
                        if cur_blk.as_ref().is_none_or(|(b, _, _)| *b != b_idx) {
                            cur_blk = seg
                                .read_event_block_ephemeral(b_idx)?
                                .map(|(_, _, base_off, buf)| (b_idx, base_off, buf));
                        }
                        if let Some((_, base_off, ref buf)) = cur_blk {
                            let s_off = hand.event_offset.saturating_sub(base_off) as usize;
                            let e_off = s_off.saturating_add(hand.event_count as usize);
                            buf.get(s_off..e_off).unwrap_or(&[])
                        } else {
                            &[]
                        }
                    };
                    if compiled.has_decision_stack_filter()
                        && !pd_stats::hand_matches_decision_stacks(hand, &rec, ev_slice, &compiled)
                    {
                        continue;
                    }
                    part.hands += 1;
                    if hand.timestamp_utc > 0 {
                        part.first_timestamp_utc = Some(
                            part.first_timestamp_utc
                                .map_or(hand.timestamp_utc, |t| t.min(hand.timestamp_utc)),
                        );
                        part.last_timestamp_utc = Some(
                            part.last_timestamp_utc
                                .map_or(hand.timestamp_utc, |t| t.max(hand.timestamp_utc)),
                        );
                    }
                    accumulate_hand_into_fingerprint(&mut part, hand, &rec, ev_slice);
                }
                Ok(part)
            })
            .collect::<Result<Vec<_>>>()
    })?;

    for part in partials {
        fp.hands += part.hands;
        if let Some(t) = part.first_timestamp_utc {
            fp.first_timestamp_utc = Some(fp.first_timestamp_utc.map_or(t, |cur| cur.min(t)));
        }
        if let Some(t) = part.last_timestamp_utc {
            fp.last_timestamp_utc = Some(fp.last_timestamp_utc.map_or(t, |cur| cur.max(t)));
        }
        merge_vec_map(&mut fp.pre_ranges, part.pre_ranges);
        merge_vec_map(&mut fp.open_sizes, part.open_sizes);
        merge_vec_map(&mut fp.post_sizes, part.post_sizes);
        merge_vec_map(&mut fp.post_by_hand, part.post_by_hand);
    }

    Ok(fp)
}

fn merge_vec_map(dst: &mut BTreeMap<String, Vec<u64>>, src: BTreeMap<String, Vec<u64>>) {
    for (k, v) in src {
        if let Some(existing) = dst.get_mut(&k) {
            if existing.len() < v.len() {
                existing.resize(v.len(), 0);
            }
            for (d, s) in existing.iter_mut().zip(v.into_iter()) {
                *d += s;
            }
        } else {
            dst.insert(k, v);
        }
    }
}

/// Extract fingerprints for a list of player IDs (`StatEngine::compute` parallelizes internally over mmap segments).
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
    let mut out = Vec::with_capacity(player_ids.len());
    for &pid in player_ids {
        if is_cancelled() {
            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
        }
        out.push(extract_player_fingerprint_cancellable(
            db,
            pid,
            query,
            is_cancelled,
        )?);
    }
    Ok(out)
}

fn accumulate_hand_into_fingerprint(
    fp: &mut PlayerFingerprint,
    hand: &HandRec,
    player: &PlayerHandRec,
    events: &[EventV2Rec],
) {
    let hero_seat = player.seat_idx;
    let bb = hand.bb_units.max(1);
    let is_hu_table = hand.n_players == 2 || (hand.flags & hand_flags::IS_HU_TABLE) != 0;
    let pos_tag: &'static str = if is_hu_table {
        "HU"
    } else {
        Position::from_u8(canonical_hero_position(hand, player)).as_str()
    };
    let combo_opt = if player.hole_len == 2 {
        Card::matrix_169_index(Card(player.hole_cards[0]), Card(player.hole_cards[1]))
    } else {
        None
    };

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
                let spot_tag = if !hero_pre_acted && pre_raises == 0 && pre_limpers == 0 {
                    Some("RFI")
                } else if !hero_pre_acted && pre_raises == 1 {
                    Some("DEF")
                } else if hero_opened_pre && pre_raises == 2 {
                    Some("V3B")
                } else {
                    None
                };

                // Component 2: pre_ranges `[fold, call, raise]`
                if let (Some(tag), Some(c169)) = (spot_tag, combo_opt) {
                    let key = format!("{tag}:{pos_tag}:{c169}");
                    let cell = fp.pre_ranges.entry(key).or_insert_with(|| vec![0, 0, 0]);
                    match act {
                        ActionKind::Fold => cell[0] += 1,
                        ActionKind::Call | ActionKind::Check => cell[1] += 1,
                        ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => cell[2] += 1,
                        _ => {}
                    }
                }

                // Component 3: open_sizes (BB buckets when opening first in; non-allin only, no "ALL" duplicate)
                if spot_tag == Some("RFI")
                    && matches!(act, ActionKind::Raise | ActionKind::Bet | ActionKind::AllIn)
                {
                    hero_opened_pre = true;
                    if (ev.flags & (ev_flags::STRICT_ALLIN | ev_flags::EFFECTIVE_ALLIN)) == 0 {
                        let bb_cents = ((ev.total_street_bet as i128) * 100 / (bb as i128)) as i64;
                        let b_idx = open_size_bucket(bb_cents);
                        let pos_key = format!("POS_{pos_tag}");
                        fp.open_sizes
                            .entry(pos_key)
                            .or_insert_with(|| vec![0; OPEN_SIZE_EDGES_BB_CENTS.len() + 1])[b_idx] += 1;
                    }
                }
                hero_pre_acted = true;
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
            // Postflop (Flop=1, Turn=2, River=3)
            let nb = street_bets[st_i];
            if is_hero {
                let st_name = match st {
                    Street::Flop => "flop",
                    Street::Turn => "turn",
                    Street::River => "river",
                    _ => "post",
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
                        let role = if nb == 0 { "bet" } else { "raise" };
                        let key = format!("{st_name}:{role}");
                        fp.post_sizes
                            .entry(key)
                            .or_insert_with(|| vec![0; POST_SIZE_EDGES_BP.len() + 1])[b_idx] += 1;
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
                    let ip_tag = if (ev.flags & ev_flags::IS_IP_ALL) != 0 {
                        "ip"
                    } else if (ev.flags & ev_flags::IS_OOP_ALL) != 0 {
                        "oop"
                    } else {
                        "mid"
                    };
                    if nb == 0 {
                        // First bet spot: [check, small(<45%), med(45-80%), large(80%+)]
                        let key = format!("{st_name}:bet:{ip_tag}:cat{cat}");
                        let cell = fp
                            .post_by_hand
                            .entry(key)
                            .or_insert_with(|| vec![0, 0, 0, 0]);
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
                        let key = format!("{st_name}:resp:{ip_tag}:cat{cat}");
                        let cell = fp
                            .post_by_hand
                            .entry(key)
                            .or_insert_with(|| vec![0, 0, 0]);
                        match act {
                            ActionKind::Fold => cell[0] += 1,
                            ActionKind::Call => cell[1] += 1,
                            ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => cell[2] += 1,
                            _ => {}
                        }
                    }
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
