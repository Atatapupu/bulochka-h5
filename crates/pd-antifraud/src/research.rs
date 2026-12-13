//! Research Run builders (`spot_map` & `subjects_compare`) and persistence helpers for
//! `meta.sqlite::research_runs` (rendered directly in the PokerDesk UI Research Hub).
//!
//! Strictly enforces:
//! - Exact `--` / `NO_DATA` honesty (`None`, NEVER substituting `0`).
//! - Raw integers `actions / opps` + raw BB / currency totals preserved in every cell.
//! - Clickable `sample_hand_uids` per cell for 1-click drilldown to the Hand Viewer & Replayer.
//! - ZERO medians anywhere (only `HonestSummary`: n, sum, mean, min..max, std_dev).

use crate::error::{AntiFraudError, Result};
use crate::stats_math::{antifraud_pool, HonestSummary};
use pd_stats::{
    collect_stat_sample_uids_batch_cancellable, query_stat_hands, DrilldownFilter, HandSet,
    MultiSubjectQuery, QueryFilter, StatDef, StatEngine, StatRegistry, StatResult, Subject,
};
use pd_storage::{Database, ResearchRunRecord};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Honest single cell inside a `spot_map` or `subjects_compare` research result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResearchCell {
    pub stat_id: String,
    pub actions: u64,
    pub opps: u64,
    /// Primary unrounded value (`pct` for frequency, `value` for mean/count/expression); `None` = `"--"`.
    pub value: Option<f64>,
    /// Display string: formatted number or `"--"` when `value.is_none()`.
    pub display: String,
    pub ev_from_node_bb_total: f64,
    pub ev_from_node_bb_mean: Option<f64>,
    pub net_bb_total: f64,
    pub net_bb_mean: Option<f64>,
    pub below_min_sample: bool,
    pub sample_hand_uids: Vec<u64>,
}

impl ResearchCell {
    pub fn from_stat(
        stat_id: String,
        res: Option<&StatResult>,
        min_sample: Option<u64>,
        decimals: usize,
        sample_hand_uids: Vec<u64>,
    ) -> Self {
        let Some(r) = res else {
            return Self {
                stat_id,
                actions: 0,
                opps: 0,
                value: None,
                display: "--".to_string(),
                ev_from_node_bb_total: 0.0,
                ev_from_node_bb_mean: None,
                net_bb_total: 0.0,
                net_bb_mean: None,
                below_min_sample: true,
                sample_hand_uids: Vec::new(),
            };
        };
        let val = r.pct.or(r.value).filter(|v| v.is_finite());
        let display = match val {
            Some(v) => format!("{v:.decimals$}"),
            None => "--".to_string(),
        };
        let below = min_sample.is_some_and(|ms| r.opps < ms);
        let ev_mean = if r.actions > 0 {
            Some(r.ev_from_node_bb_total / (r.actions as f64))
        } else {
            None
        };
        let net_mean = if r.actions > 0 {
            Some(r.net_bb_total / (r.actions as f64))
        } else {
            None
        };
        Self {
            stat_id,
            actions: r.actions,
            opps: r.opps,
            value: val,
            display,
            ev_from_node_bb_total: r.ev_from_node_bb_total,
            ev_from_node_bb_mean: ev_mean,
            net_bb_total: r.net_bb_total,
            net_bb_mean: net_mean,
            below_min_sample: below,
            sample_hand_uids,
        }
    }
}

// ============================================================================
// 1. `spot_map` Builder (2D Spot Matrix for a Subject)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpotMapAxisItem {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub filter: Option<QueryFilter>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpotMapBinding {
    pub row_id: String,
    pub col_id: String,
    pub stat_id: String,
    #[serde(default)]
    pub filter_override: Option<QueryFilter>,
    #[serde(default)]
    pub min_sample: Option<u64>,
    #[serde(default = "default_decimals")]
    pub decimals: usize,
}

fn default_decimals() -> usize {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpotMapSpec {
    pub title: String,
    pub subject: Subject,
    pub subject_label: String,
    #[serde(default)]
    pub base_filter: QueryFilter,
    pub rows: Vec<SpotMapAxisItem>,
    pub cols: Vec<SpotMapAxisItem>,
    pub bindings: Vec<SpotMapBinding>,
    /// Maximum sample hand UIDs captured per cell for 1-click Hand Viewer drilldown.
    #[serde(default = "default_cell_samples")]
    pub max_sample_hands: usize,
}

fn default_cell_samples() -> usize {
    16
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpotMapPayload {
    pub kind: String,
    pub title: String,
    pub subject_label: String,
    pub db_snapshot_sig: String,
    pub rows: Vec<SpotMapAxisItem>,
    pub cols: Vec<SpotMapAxisItem>,
    /// Keyed as `"<row_id>::<col_id>"`.
    pub cells: BTreeMap<String, ResearchCell>,
    /// Honest Mean / Sum / n / Min..Max / sigma per row (NO medians).
    pub row_summaries: BTreeMap<String, HonestSummary>,
    /// Honest Mean / Sum / n / Min..Max / sigma per column (NO medians).
    pub col_summaries: BTreeMap<String, HonestSummary>,
}

fn merge_filters(base: &QueryFilter, overlay: Option<&QueryFilter>) -> QueryFilter {
    let Some(ov) = overlay else {
        return base.clone();
    };
    let mut out = base.clone();
    if !ov.rooms.is_empty() {
        out.rooms = ov.rooms.clone();
    }
    if !ov.game_types.is_empty() {
        out.game_types = ov.game_types.clone();
    }
    if !ov.game_formats.is_empty() {
        out.game_formats = ov.game_formats.clone();
    }
    if ov.min_bb_units.is_some() {
        out.min_bb_units = ov.min_bb_units;
    }
    if ov.max_bb_units.is_some() {
        out.max_bb_units = ov.max_bb_units;
    }
    if ov.only_unknown_buyin {
        out.only_unknown_buyin = true;
        out.min_buyin_cents = None;
        out.max_buyin_cents = None;
    } else if ov.min_buyin_cents.is_some() || ov.max_buyin_cents.is_some() {
        out.only_unknown_buyin = false;
        if ov.min_buyin_cents.is_some() {
            out.min_buyin_cents = ov.min_buyin_cents;
        }
        if ov.max_buyin_cents.is_some() {
            out.max_buyin_cents = ov.max_buyin_cents;
        }
    }
    if ov.min_timestamp_utc.is_some() {
        out.min_timestamp_utc = ov.min_timestamp_utc;
    }
    if ov.max_timestamp_utc.is_some() {
        out.max_timestamp_utc = ov.max_timestamp_utc;
    }
    if ov.min_table_max.is_some() {
        out.min_table_max = ov.min_table_max;
    }
    if ov.max_table_max.is_some() {
        out.max_table_max = ov.max_table_max;
    }
    if ov.min_players.is_some() {
        out.min_players = ov.min_players;
    }
    if ov.max_players.is_some() {
        out.max_players = ov.max_players;
    }
    if !ov.positions.is_empty() {
        out.positions = ov.positions.clone();
    }
    if !ov.stack_filters.is_empty() {
        out.stack_filters.extend(ov.stack_filters.iter().cloned());
    }
    if ov.exclude_walks {
        out.exclude_walks = true;
    }
    if ov.only_with_hole_cards {
        out.only_with_hole_cards = true;
    }
    out.board_texture_all |= ov.board_texture_all;
    if ov.board_texture_any != 0 {
        out.board_texture_any = ov.board_texture_any;
    }
    out.board_texture_none |= ov.board_texture_none;
    out.hand_flags_all |= ov.hand_flags_all;
    out.hand_flags_none |= ov.hand_flags_none;
    if !ov.battle_royale_stages.is_empty() {
        out.battle_royale_stages = ov.battle_royale_stages.clone();
    }
    out
}

/// Maximum concurrent outer DB scans spawned by `build_spot_map` / `build_subjects_compare`.
/// Bounds peak RAM/I/O on wide multi-filter SpotMaps while keeping 2–4 subject compares fully parallel.
const MAX_RESEARCH_CONCURRENCY: usize = 4;

/// Evaluate a 2D `spot_map` research matrix directly against `.pddb`.
pub fn build_spot_map(
    db: &Database,
    registry: &StatRegistry,
    spec: &SpotMapSpec,
) -> Result<SpotMapPayload> {
    let row_filters: BTreeMap<&str, Option<&QueryFilter>> = spec
        .rows
        .iter()
        .map(|r| (r.id.as_str(), r.filter.as_ref()))
        .collect();
    let col_filters: BTreeMap<&str, Option<&QueryFilter>> = spec
        .cols
        .iter()
        .map(|c| (c.id.as_str(), c.filter.as_ref()))
        .collect();

    // Group bindings sharing an identical effective QueryFilter so each filter scans the DB ONCE.
    struct SpotFilterGroup {
        query: QueryFilter,
        binding_indices: Vec<usize>,
        stat_ids: Vec<String>,
    }
    let mut filter_key_to_grp: HashMap<String, usize> = HashMap::new();
    let mut groups: Vec<SpotFilterGroup> = Vec::new();
    for (idx, b) in spec.bindings.iter().enumerate() {
        let mut q = merge_filters(
            &spec.base_filter,
            row_filters.get(b.row_id.as_str()).copied().flatten(),
        );
        q = merge_filters(&q, col_filters.get(b.col_id.as_str()).copied().flatten());
        q = merge_filters(&q, b.filter_override.as_ref());
        let q_key = serde_json::to_string(&q)?;
        let grp_idx = if let Some(&g) = filter_key_to_grp.get(&q_key) {
            g
        } else {
            let g = groups.len();
            filter_key_to_grp.insert(q_key, g);
            groups.push(SpotFilterGroup {
                query: q,
                binding_indices: Vec::new(),
                stat_ids: Vec::new(),
            });
            g
        };
        let grp = &mut groups[grp_idx];
        grp.binding_indices.push(idx);
        if !grp.stat_ids.iter().any(|s| s == &b.stat_id) {
            grp.stat_ids.push(b.stat_id.clone());
        }
    }

    // Compute all filter groups (each group batches all stats sharing that filter in ONE VM scan;
    // bounded to at most MAX_RESEARCH_CONCURRENCY concurrent outer DB scans).
    let group_maps: Vec<HashMap<String, StatResult>> = if groups.len() <= 1 {
        groups
            .iter()
            .map(|g| {
                let ids: Vec<&str> = g.stat_ids.iter().map(String::as_str).collect();
                Ok(StatEngine::compute(db, registry, &spec.subject, &g.query, &ids)?)
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        let mut all_maps = Vec::with_capacity(groups.len());
        for chunk in groups.chunks(MAX_RESEARCH_CONCURRENCY) {
            let chunk_maps: Vec<HashMap<String, StatResult>> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|g| {
                        scope.spawn(move || -> Result<HashMap<String, StatResult>> {
                            let ids: Vec<&str> = g.stat_ids.iter().map(String::as_str).collect();
                            Ok(StatEngine::compute(db, registry, &spec.subject, &g.query, &ids)?)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("spot_map group worker panicked"))
                    .collect::<Result<Vec<_>>>()
            })?;
            all_maps.extend(chunk_maps);
        }
        all_maps
    };

    // Resolve sample UIDs in parallel ONLY for cells with non-zero opps (and non-zero actions for plain stats).
    let mut binding_to_group: Vec<usize> = vec![0; spec.bindings.len()];
    for (g_idx, g) in groups.iter().enumerate() {
        for &b_idx in &g.binding_indices {
            binding_to_group[b_idx] = g_idx;
        }
    }
    let sample_jobs: Vec<usize> = if spec.max_sample_hands > 0 {
        spec.bindings
            .iter()
            .enumerate()
            .filter_map(|(b_idx, b)| {
                let g_idx = binding_to_group[b_idx];
                let res = group_maps[g_idx].get(&b.stat_id)?;
                if res.opps == 0 {
                    return None;
                }
                if matches!(registry.get(&b.stat_id), Some(StatDef::Plain(_))) && res.actions == 0 {
                    return None;
                }
                Some(b_idx)
            })
            .collect()
    } else {
        Vec::new()
    };

    let sample_results: HashMap<usize, Vec<u64>> = if sample_jobs.is_empty() {
        HashMap::new()
    } else {
        antifraud_pool().install(|| {
            sample_jobs
                .par_iter()
                .map(|&b_idx| {
                    let b = &spec.bindings[b_idx];
                    let g = &groups[binding_to_group[b_idx]];
                    let uids = query_stat_hands(
                        db,
                        registry,
                        &spec.subject,
                        &g.query,
                        &b.stat_id,
                        HandSet::Action,
                        None,
                        &DrilldownFilter::none(),
                        spec.max_sample_hands,
                        0,
                    )
                    .map(|dd| dd.hands.into_iter().map(|e| e.hand_uid).collect())
                    .unwrap_or_default();
                    (b_idx, uids)
                })
                .collect()
        })
    };

    let mut cells = BTreeMap::new();
    for (b_idx, b) in spec.bindings.iter().enumerate() {
        let g_idx = binding_to_group[b_idx];
        let res = group_maps[g_idx].get(&b.stat_id);
        let sample_uids = sample_results.get(&b_idx).cloned().unwrap_or_default();
        let cell_key = format!("{}::{}", b.row_id, b.col_id);
        cells.insert(
            cell_key,
            ResearchCell::from_stat(
                b.stat_id.clone(),
                res,
                b.min_sample,
                b.decimals,
                sample_uids,
            ),
        );
    }

    let mut row_summaries = BTreeMap::new();
    for r in &spec.rows {
        let vals: Vec<f64> = spec
            .cols
            .iter()
            .filter_map(|c| cells.get(&format!("{}::{}", r.id, c.id)).and_then(|x| x.value))
            .collect();
        row_summaries.insert(r.id.clone(), HonestSummary::from_slice(&vals));
    }
    let mut col_summaries = BTreeMap::new();
    for c in &spec.cols {
        let vals: Vec<f64> = spec
            .rows
            .iter()
            .filter_map(|r| cells.get(&format!("{}::{}", r.id, c.id)).and_then(|x| x.value))
            .collect();
        col_summaries.insert(c.id.clone(), HonestSummary::from_slice(&vals));
    }

    Ok(SpotMapPayload {
        kind: "spot_map".into(),
        title: spec.title.clone(),
        subject_label: spec.subject_label.clone(),
        db_snapshot_sig: db.db_snapshot_sig(),
        rows: spec.rows.clone(),
        cols: spec.cols.clone(),
        cells,
        row_summaries,
        col_summaries,
    })
}

// ============================================================================
// 2. `subjects_compare` Builder (Stats x Subjects Comparison Matrix)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompareSubjectSpec {
    pub id: String,
    pub label: String,
    pub subject: Subject,
    #[serde(default)]
    pub filter_override: Option<QueryFilter>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompareStatRowSpec {
    pub stat_id: String,
    pub label: String,
    #[serde(default)]
    pub min_sample: Option<u64>,
    #[serde(default = "default_decimals")]
    pub decimals: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubjectsCompareSpec {
    pub title: String,
    #[serde(default)]
    pub base_filter: QueryFilter,
    pub subjects: Vec<CompareSubjectSpec>,
    pub stats: Vec<CompareStatRowSpec>,
    /// Optional subject ID used as reference for `deltas_vs_reference` (e.g. pool or hero).
    #[serde(default)]
    pub reference_subject_id: Option<String>,
    #[serde(default = "default_cell_samples")]
    pub max_sample_hands: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubjectsCompareRow {
    pub stat_id: String,
    pub label: String,
    pub min_sample: Option<u64>,
    /// Subject ID -> exact cell.
    pub by_subject: BTreeMap<String, ResearchCell>,
    /// Subject ID -> `subject_val - reference_val` (`None` if either is `NO_DATA`).
    pub deltas_vs_reference: BTreeMap<String, Option<f64>>,
    /// Honest Mean / Sum / n / Min..Max / sigma across subjects for this stat (NO medians).
    pub summary: HonestSummary,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubjectsComparePayload {
    pub kind: String,
    pub title: String,
    pub db_snapshot_sig: String,
    pub reference_subject_id: Option<String>,
    pub subjects: Vec<(String, String)>,
    pub rows: Vec<SubjectsCompareRow>,
}

/// Evaluate a `subjects_compare` matrix (stats x players/aliases/cohorts/pool) directly against `.pddb`.
pub fn build_subjects_compare(
    db: &Database,
    registry: &StatRegistry,
    spec: &SubjectsCompareSpec,
) -> Result<SubjectsComparePayload> {
    build_subjects_compare_cancellable(db, registry, spec, &|| false)
}

/// Compute stats for all `(subject, effective_query)` specs using single-pass
/// `StatEngine::compute_multi_subject_cancellable` whenever any subject is Pool/Room or the
/// combined explicit subjects are dense, while keeping fast parallel CSR for tiny 2–3 player
/// head-to-head comparisons.
fn compute_compare_subjects_stats<F>(
    db: &Database,
    registry: &StatRegistry,
    prepared: &[(&Subject, QueryFilter)],
    stat_ids: &[&str],
    is_cancelled: &F,
) -> Result<Vec<HashMap<String, StatResult>>>
where
    F: Fn() -> bool + Sync,
{
    if prepared.is_empty() {
        return Ok(Vec::new());
    }
    if prepared.len() == 1 {
        let (subj, q) = &prepared[0];
        let computed =
            StatEngine::compute_cancellable(db, registry, subj, q, stat_ids, is_cancelled)?;
        return Ok(vec![computed]);
    }
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }

    let any_pool = prepared
        .iter()
        .any(|(subj, _)| subj.explicit_members().is_none());
    let use_multi_subject = if any_pool || prepared.len() >= 16 {
        true
    } else {
        let mut unique_pids = std::collections::HashSet::new();
        for (subj, _) in prepared {
            if let Some(members) = subj.explicit_members() {
                for m in members {
                    unique_pids.insert(m.player_id);
                }
            }
        }
        if unique_pids.len() >= 256 {
            true
        } else {
            let has_tombstones = db.has_tombstoned_uploads();
            let mut total_db_seats = 0u64;
            let mut est_seats = 0u64;
            for seg in db.segments() {
                let hdr = seg.header();
                if has_tombstones && hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
                    continue;
                }
                total_db_seats = total_db_seats.saturating_add(hdr.n_player_hands);
                for &pid in &unique_pids {
                    if let Some(e) = seg.player_csr_entry(pid) {
                        est_seats = est_seats.saturating_add(e.count as u64);
                    }
                }
            }
            total_db_seats == 0 || est_seats.saturating_mul(8) >= total_db_seats
        }
    };

    if use_multi_subject {
        let queries: Vec<MultiSubjectQuery<'_>> = prepared
            .iter()
            .map(|(subj, q)| MultiSubjectQuery {
                subject: subj,
                filter: q,
            })
            .collect();
        return Ok(StatEngine::compute_multi_subject_cancellable(
            db,
            registry,
            &queries,
            stat_ids,
            is_cancelled,
        )?);
    }

    let mut all_out = Vec::with_capacity(prepared.len());
    for chunk in prepared.chunks(MAX_RESEARCH_CONCURRENCY) {
        if is_cancelled() {
            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
        }
        let chunk_res: Vec<HashMap<String, StatResult>> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|(subj, q)| {
                    scope.spawn(move || -> Result<HashMap<String, StatResult>> {
                        if is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        Ok(StatEngine::compute_cancellable(
                            db,
                            registry,
                            subj,
                            q,
                            stat_ids,
                            is_cancelled,
                        )?)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("subjects_compare stats worker panicked"))
                .collect::<Result<Vec<_>>>()
        })?;
        all_out.extend(chunk_res);
    }
    Ok(all_out)
}

/// Cooperatively cancellable variant of [`build_subjects_compare`].
pub fn build_subjects_compare_cancellable<F>(
    db: &Database,
    registry: &StatRegistry,
    spec: &SubjectsCompareSpec,
    is_cancelled: &F,
) -> Result<SubjectsComparePayload>
where
    F: Fn() -> bool + Sync,
{
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    let stat_ids: Vec<&str> = spec.stats.iter().map(|s| s.stat_id.as_str()).collect();
    let prepared: Vec<(&Subject, QueryFilter)> = spec
        .subjects
        .iter()
        .map(|s| (&s.subject, merge_filters(&spec.base_filter, s.filter_override.as_ref())))
        .collect();

    // Phase 1: Compute stats across all subjects concurrently (clean drop-in point for WS2 `compute_multi_subject`).
    let computed_vec =
        compute_compare_subjects_stats(db, registry, &prepared, &stat_ids, is_cancelled)?;

    // Phase 2: Collect sample UIDs concurrently across subjects, skipping provably 0-opp / 0-action plain stats
    // so `collect_stat_sample_uids_batch_cancellable` early-stops as soon as all active stats fill!
    let sample_maps: Vec<HashMap<String, Vec<u64>>> = if spec.max_sample_hands == 0
        || prepared.is_empty()
    {
        vec![HashMap::new(); prepared.len()]
    } else if prepared.len() == 1 {
        let (subj, q) = &prepared[0];
        let active_ids: Vec<&str> = stat_ids
            .iter()
            .copied()
            .filter(|&sid| {
                let Some(r) = computed_vec[0].get(sid) else {
                    return false;
                };
                if r.opps == 0 {
                    return false;
                }
                if matches!(registry.get(sid), Some(StatDef::Plain(_))) && r.actions == 0 {
                    return false;
                }
                true
            })
            .collect();
        let m = if active_ids.is_empty() {
            HashMap::new()
        } else {
            match collect_stat_sample_uids_batch_cancellable(
                db,
                registry,
                subj,
                q,
                &active_ids,
                spec.max_sample_hands,
                is_cancelled,
            ) {
                Ok(m) => m,
                Err(pd_stats::StatsError::Cancelled) => {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                Err(_) => HashMap::new(),
            }
        };
        vec![m]
    } else {
        let mut all_samples = Vec::with_capacity(prepared.len());
        let paired: Vec<(&(&Subject, QueryFilter), &HashMap<String, StatResult>)> =
            prepared.iter().zip(computed_vec.iter()).collect();
        for chunk in paired.chunks(MAX_RESEARCH_CONCURRENCY) {
            if is_cancelled() {
                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
            }
            let chunk_maps: Vec<HashMap<String, Vec<u64>>> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|&((subj, q), computed)| {
                        let active_ids: Vec<&str> = stat_ids
                            .iter()
                            .copied()
                            .filter(|&sid| {
                                let Some(r) = computed.get(sid) else {
                                    return false;
                                };
                                if r.opps == 0 {
                                    return false;
                                }
                                if matches!(registry.get(sid), Some(StatDef::Plain(_)))
                                    && r.actions == 0
                                {
                                    return false;
                                }
                                true
                            })
                            .collect();
                        scope.spawn(move || -> Result<HashMap<String, Vec<u64>>> {
                            if is_cancelled() {
                                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                            }
                            if active_ids.is_empty() {
                                return Ok(HashMap::new());
                            }
                            match collect_stat_sample_uids_batch_cancellable(
                                db,
                                registry,
                                subj,
                                q,
                                &active_ids,
                                spec.max_sample_hands,
                                is_cancelled,
                            ) {
                                Ok(m) => Ok(m),
                                Err(pd_stats::StatsError::Cancelled) => {
                                    Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled))
                                }
                                Err(_) => Ok(HashMap::new()),
                            }
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("subjects_compare sample worker panicked"))
                    .collect::<Result<Vec<_>>>()
            })?;
            all_samples.extend(chunk_maps);
        }
        all_samples
    };

    let mut per_subject: BTreeMap<
        String,
        (HashMap<String, StatResult>, HashMap<String, Vec<u64>>),
    > = BTreeMap::new();
    for ((s, computed), sample_map) in spec
        .subjects
        .iter()
        .zip(computed_vec.into_iter())
        .zip(sample_maps.into_iter())
    {
        per_subject.insert(s.id.clone(), (computed, sample_map));
    }

    let mut rows = Vec::with_capacity(spec.stats.len());
    for st in &spec.stats {
        let mut by_subject = BTreeMap::new();
        let mut vals = Vec::new();
        for s in &spec.subjects {
            let (map, sample_map) = &per_subject[&s.id];
            let res = map.get(&st.stat_id);
            let sample_uids = if spec.max_sample_hands > 0 && res.is_some_and(|r| r.opps > 0) {
                sample_map.get(&st.stat_id).cloned().unwrap_or_default()
            } else {
                Vec::new()
            };
            let cell = ResearchCell::from_stat(
                st.stat_id.clone(),
                res,
                st.min_sample,
                st.decimals,
                sample_uids,
            );
            if let Some(v) = cell.value {
                vals.push(v);
            }
            by_subject.insert(s.id.clone(), cell);
        }

        let ref_val = spec
            .reference_subject_id
            .as_ref()
            .and_then(|rid| by_subject.get(rid))
            .and_then(|c| c.value);

        let mut deltas = BTreeMap::new();
        if let Some(rv) = ref_val {
            for s in &spec.subjects {
                let d = by_subject
                    .get(&s.id)
                    .and_then(|c| c.value)
                    .map(|v| v - rv);
                deltas.insert(s.id.clone(), d);
            }
        }

        rows.push(SubjectsCompareRow {
            stat_id: st.stat_id.clone(),
            label: st.label.clone(),
            min_sample: st.min_sample,
            by_subject,
            deltas_vs_reference: deltas,
            summary: HonestSummary::from_slice(&vals),
        });
    }

    Ok(SubjectsComparePayload {
        kind: "subjects_compare".into(),
        title: spec.title.clone(),
        db_snapshot_sig: db.db_snapshot_sig(),
        reference_subject_id: spec.reference_subject_id.clone(),
        subjects: spec
            .subjects
            .iter()
            .map(|s| (s.id.clone(), s.label.clone()))
            .collect(),
        rows,
    })
}

/// Persist any structured research result (`spot_map`, `subjects_compare`, `table`, `distribution`,
/// `range_13x13`, `antifraud_run`) into `meta.sqlite::research_runs` with exact `db_snapshot_sig`.
pub fn save_research_run<P: Serialize, D: Serialize>(
    db: &mut Database,
    title: &str,
    kind: &str,
    script_path: &str,
    script_hash: &str,
    params: &P,
    payload: &D,
) -> Result<ResearchRunRecord> {
    let mut params_val = serde_json::to_value(params)?;
    if let Some(obj) = params_val.as_object_mut() {
        obj.entry("db_snapshot_sig".to_string())
            .or_insert_with(|| serde_json::Value::String(db.db_snapshot_sig()));
    }
    let params_json = serde_json::to_string(&params_val)?;
    let payload_json = serde_json::to_string(payload)?;
    let rec = db.create_research_run(
        title,
        kind,
        script_path,
        script_hash,
        &params_json,
        &payload_json,
    )?;
    Ok(rec)
}

#[cfg(test)]
mod ws4_parity_tests {
    use super::*;
    use pd_model::{
        canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards,
        RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
    };
    use pd_stats::default_registry;

    #[test]
    fn ws4_spot_map_filter_batching_and_subjects_compare_exact() {
        let dir = std::env::temp_dir().join(format!(
            "pd_af_ws4_res_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 100 * UNIT_SCALE;

        let mut hands = Vec::new();
        for i in 0..8 {
            let seats = vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "HeroR".into(),
                    starting_stack: 100 * bb,
                    bounty: 0,
                    is_hero: true,
                    is_sitting_out: false,
                    hole_cards: HoleCards::parse_tokens("As Ks"),
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "VillainR".into(),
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
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            ];
            if i % 2 == 0 {
                events.push(RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: 3 * bb,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
                events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0));
                events.push(RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 2 * bb));
                events.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 2 * bb));
            } else {
                events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0));
                events.push(RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2));
                events.push(RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb));
            }
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: format!("res_{i}"),
                tournament_id: None,
                table_name: "R1".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 2,
                button_seat: 1,
                timestamp_utc: 1_750_500_000 + i * 60,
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
                boards: BoardSet::EMPTY,
                raw_text: format!("Hand #res_{i}"),
            };
            hands.push(canonicalize_and_verify(raw, 1, 1).unwrap());
        }
        db.ingest_hands("res.txt", hands, vec![]).unwrap();

        let reg = default_registry();
        let hero_id = db.resolve_player_id(Room::PokerStars, "HeroR").unwrap().unwrap();
        let vil_id = db.resolve_player_id(Room::PokerStars, "VillainR").unwrap().unwrap();

        let spot = build_spot_map(
            &db,
            &reg,
            &SpotMapSpec {
                title: "SpotParity".into(),
                subject: Subject::player(hero_id),
                subject_label: "HeroR".into(),
                base_filter: QueryFilter::new(),
                rows: vec![SpotMapAxisItem {
                    id: "all".into(),
                    label: "All".into(),
                    filter: None,
                }],
                cols: vec![
                    SpotMapAxisItem {
                        id: "vpip".into(),
                        label: "VPIP".into(),
                        filter: None,
                    },
                    SpotMapAxisItem {
                        id: "pfr".into(),
                        label: "PFR".into(),
                        filter: None,
                    },
                    SpotMapAxisItem {
                        id: "cbet".into(),
                        label: "CBet".into(),
                        filter: None,
                    },
                ],
                bindings: vec![
                    SpotMapBinding {
                        row_id: "all".into(),
                        col_id: "vpip".into(),
                        stat_id: "VPIP".into(),
                        filter_override: None,
                        min_sample: None,
                        decimals: 1,
                    },
                    SpotMapBinding {
                        row_id: "all".into(),
                        col_id: "pfr".into(),
                        stat_id: "PFR".into(),
                        filter_override: None,
                        min_sample: None,
                        decimals: 1,
                    },
                    SpotMapBinding {
                        row_id: "all".into(),
                        col_id: "cbet".into(),
                        stat_id: "CBet Flop".into(),
                        filter_override: None,
                        min_sample: None,
                        decimals: 1,
                    },
                ],
                max_sample_hands: 5,
            },
        )
        .unwrap();

        assert_eq!(spot.cells["all::vpip"].actions, 4);
        assert_eq!(spot.cells["all::vpip"].opps, 8);
        assert_eq!(spot.cells["all::vpip"].sample_hand_uids.len(), 4);
        assert_eq!(spot.cells["all::pfr"].actions, 4);
        assert_eq!(spot.cells["all::cbet"].opps, 0);
        assert!(spot.cells["all::cbet"].sample_hand_uids.is_empty());

        let cmp = build_subjects_compare(
            &db,
            &reg,
            &SubjectsCompareSpec {
                title: "CmpParity".into(),
                base_filter: QueryFilter::new(),
                subjects: vec![
                    CompareSubjectSpec {
                        id: "hero".into(),
                        label: "HeroR".into(),
                        subject: Subject::player(hero_id),
                        filter_override: None,
                    },
                    CompareSubjectSpec {
                        id: "vil".into(),
                        label: "VillainR".into(),
                        subject: Subject::player(vil_id),
                        filter_override: None,
                    },
                    CompareSubjectSpec {
                        id: "pool".into(),
                        label: "Pool".into(),
                        subject: Subject::AllPlayers,
                        filter_override: None,
                    },
                ],
                stats: vec![
                    CompareStatRowSpec {
                        stat_id: "VPIP".into(),
                        label: "VPIP".into(),
                        min_sample: None,
                        decimals: 1,
                    },
                    CompareStatRowSpec {
                        stat_id: "CBet Flop".into(),
                        label: "CBet".into(),
                        min_sample: None,
                        decimals: 1,
                    },
                ],
                reference_subject_id: Some("pool".into()),
                max_sample_hands: 5,
            },
        )
        .unwrap();
        assert_eq!(cmp.rows.len(), 2);
        assert_eq!(cmp.rows[0].by_subject["hero"].actions, 4);
        assert_eq!(cmp.rows[0].by_subject["hero"].opps, 8);
        assert_eq!(cmp.rows[0].by_subject["hero"].sample_hand_uids.len(), 4);
        assert_eq!(cmp.rows[0].by_subject["vil"].actions, 0);
        assert!(cmp.rows[0].by_subject["vil"].sample_hand_uids.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
