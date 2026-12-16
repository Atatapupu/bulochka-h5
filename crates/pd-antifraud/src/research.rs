//! Research Run builders (`spot_map` & `subjects_compare`) and persistence helpers for
//! `meta.sqlite::research_runs` (rendered directly in the PokerDesk UI Research Hub).
//!
//! Strictly enforces:
//! - Exact `--` / `NO_DATA` honesty (`None`, NEVER substituting `0`).
//! - Raw integers `actions / opps` + raw BB / currency totals preserved in every cell.
//! - Clickable `sample_hand_uids` per cell for 1-click drilldown to the Hand Viewer & Replayer.
//! - ZERO medians anywhere (only `HonestSummary`: n, sum, mean, min..max, std_dev).

use crate::error::{AntiFraudError, Result};
use crate::stats_math::HonestSummary;
use pd_stats::{
    collect_stat_sample_uids_batch_cancellable, query_stat_hands, DrilldownFilter, HandSet,
    QueryFilter, StatEngine, StatRegistry, StatResult, Subject,
};
use pd_storage::{Database, ResearchRunRecord};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
    pub ev_from_node_bb_total: Option<f64>,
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
                ev_from_node_bb_total: None,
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
        let ev_mean = if !r.ev_pending && r.actions > 0 {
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
            ev_from_node_bb_total: (!r.ev_pending).then_some(r.ev_from_node_bb_total),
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

    let mut cells = BTreeMap::new();
    for b in &spec.bindings {
        let mut q = merge_filters(&spec.base_filter, row_filters.get(b.row_id.as_str()).copied().flatten());
        q = merge_filters(&q, col_filters.get(b.col_id.as_str()).copied().flatten());
        q = merge_filters(&q, b.filter_override.as_ref());

        let stat_map = StatEngine::compute(db, registry, &spec.subject, &q, &[b.stat_id.as_str()])?;
        let res = stat_map.get(&b.stat_id);
        let sample_uids = if spec.max_sample_hands > 0 && res.is_some_and(|r| r.opps > 0) {
            query_stat_hands(
                db,
                registry,
                &spec.subject,
                &q,
                &b.stat_id,
                HandSet::Action,
                None,
                &DrilldownFilter::none(),
                spec.max_sample_hands,
                0,
            )
            .map(|dd| dd.hands.into_iter().map(|e| e.hand_uid).collect())
            .unwrap_or_default()
        } else {
            Vec::new()
        };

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

    // Compute each subject in a single batched StatEngine pass + single-pass sample UID collector
    let mut per_subject: BTreeMap<
        String,
        (
            std::collections::HashMap<String, StatResult>,
            std::collections::HashMap<String, Vec<u64>>,
        ),
    > = BTreeMap::new();
    for s in &spec.subjects {
        if is_cancelled() {
            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
        }
        let q = merge_filters(&spec.base_filter, s.filter_override.as_ref());
        let computed = StatEngine::compute_cancellable(db, registry, &s.subject, &q, &stat_ids, is_cancelled)?;
        let sample_map = if spec.max_sample_hands > 0 {
            match collect_stat_sample_uids_batch_cancellable(
                db,
                registry,
                &s.subject,
                &q,
                &stat_ids,
                spec.max_sample_hands,
                is_cancelled,
            ) {
                Ok(m) => m,
                Err(pd_stats::StatsError::Cancelled) => {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                Err(_) => std::collections::HashMap::new(),
            }
        } else {
            std::collections::HashMap::new()
        };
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
