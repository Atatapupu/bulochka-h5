use crate::dto::{
    build_query_filter, hand_set_str, parse_hand_set, parse_postflop_category,
    parse_sizing_basis, postflop_category_str, resolve_combo_mask, resolve_subject_global,
    sizing_basis_str, street_str, FilterSpec, StatSummaryDto, SubjectSpec,
};
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, CancelOnDrop};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
pub use pd_h2n::resolve_stat_id_in_registry;
use pd_model::{ev_flags, ActionKind, Card, Street};
pub use pd_stats::{
    build_plain_stat_from_spec, compile_custom_stat_spec_into_registry,
    compile_custom_stat_spec_into_registry_with_group, compile_custom_stats_two_pass,
    CustomStatStoredSpec, ExpressionBuilderSpec, PlainBuilderSpec,
};
use pd_stats::{
    combo_169_label, compute_cell_distribution_with_hands_and_cache, is_identity_value_expr,
    query_stat_hands_with_minus_set_and_cache, query_stat_hands_with_minus_set_cancellable,
    BxCounts, CellDistributionRequest,
    DrilldownEntry, DrilldownFilter, ExpressionStatDef, FcrCounts, HandSet, HistogramSpec,
    InlineDrilldownSpec, Matrix13x13, PostflopCategoryBreakdown, PostflopDiagram19, Pred,
    SizingBasis, StatDef, StatEngine, StatRegistry, StatScope, StatValueMode,
    CANONICAL_NUMERIC_FIELDS, H2N_STRENGTH_META, H2N_STRENGTH_SLOTS,
};
use pd_storage::{Database, PlayerSummaryRecord};
use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

// ============================================================================
// GET /api/stats/catalog
// ============================================================================

#[derive(Serialize)]
pub struct CatalogStatDto {
    pub id: String,
    pub group: String,
    pub kind: &'static str,
    pub scope: Option<String>,
    pub value_mode: &'static str,
    pub description: String,
}

#[derive(Serialize)]
pub struct StatsCatalogResponse {
    pub stats: Vec<CatalogStatDto>,
    pub numeric_fields: Vec<&'static str>,
}

pub async fn stats_catalog(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<StatsCatalogResponse>> {
    let resp = tokio::task::spawn_blocking(move || -> StatsCatalogResponse {
        let reg = state.build_registry_with_custom_stats();
        // Expose ONLY the 53 core built-in stats + user's saved custom stats
        // (internal legacy/AntiFraud aliases remain resolvable in `default_registry` for saved popups/AntiFraud).
        let custom_ids: std::collections::HashSet<String> = state
            .global_config
            .lock()
            .ok()
            .and_then(|cfg| cfg.list_custom_stats(None).ok())
            .map(|list| {
                list.into_iter()
                    .map(|rec| rec.stat_id.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();

        let mut stats = Vec::with_capacity(pd_stats::CORE_BUILTIN_STAT_IDS.len() + custom_ids.len());
        let mut push_stat = |id: &str| {
            if let Some(def) = reg.get(id) {
                match def {
                    StatDef::Plain(p) => {
                        let vm = match p.value_mode {
                            StatValueMode::Frequency => "frequency_pct",
                            StatValueMode::Mean { .. } => "mean",
                            StatValueMode::Count => "count",
                        };
                        stats.push(CatalogStatDto {
                            id: p.id.clone(),
                            group: p.group.clone(),
                            kind: "plain",
                            scope: Some(format!("{:?}", p.scope)),
                            value_mode: vm,
                            description: p.description.clone(),
                        });
                    }
                    StatDef::Expression(e) => {
                        stats.push(CatalogStatDto {
                            id: e.id.clone(),
                            group: e.group.clone(),
                            kind: "expression",
                            scope: None,
                            value_mode: "expression",
                            description: e.description.clone(),
                        });
                    }
                }
            }
        };

        for &core_id in pd_stats::CORE_BUILTIN_STAT_IDS {
            push_stat(core_id);
        }
        let mut custom_list: Vec<String> = reg
            .all_ids()
            .into_iter()
            .filter(|id| {
                !pd_stats::is_core_builtin_stat_id(id)
                    && custom_ids.contains(&id.to_ascii_lowercase())
            })
            .map(String::from)
            .collect();
        custom_list.sort_by_key(|id| id.to_ascii_lowercase());
        for cid in custom_list {
            push_stat(&cid);
        }

        let numeric_fields = CANONICAL_NUMERIC_FIELDS.to_vec();

        StatsCatalogResponse {
            stats,
            numeric_fields,
        }
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))?;

    Ok(Json(resp))
}

// ============================================================================
// Shared Drilldown Hand DTO
// ============================================================================

#[derive(Clone, Debug, Serialize)]
pub struct HandStripActionDto {
    pub code: String,
    pub kind: &'static str,
    pub is_hero: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eff_bb: Option<i32>,
    #[serde(default)]
    pub is_allin: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct HandStripStreetDto {
    pub street: &'static str,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pot_bb: Option<i32>,
    pub actions: Vec<HandStripActionDto>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DrilldownHandDto {
    pub hand_uid: u64,
    pub player_id: u64,
    pub player_name: String,
    pub timestamp_utc: i64,
    pub room: String,
    pub position: String,
    pub hole_cards: Vec<String>,
    pub board_cards: Vec<String>,
    pub combo_label: Option<String>,
    pub postflop_category: Option<String>,
    pub street: Option<String>,
    pub action: Option<String>,
    pub sizing_bp: Option<i64>,
    pub net_bb: f64,
    pub ev_net_bb: Option<f64>,
    pub ev_from_node_bb: Option<f64>,
    pub is_action: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timeline: Vec<HandStripStreetDto>,
}

fn fmt_strip_bb(v: f64) -> String {
    if !v.is_finite() || v <= 0.0 {
        return "0".to_string();
    }
    if v >= 100.0 || (v - v.round()).abs() < 0.04 {
        return format!("{:.0}", v.round());
    }
    let raw = if v >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    };
    raw.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn build_hand_strip_timeline(
    h: &pd_model::HandRec,
    events: &[pd_model::EventV2Rec],
    focus_seat_idx: u8,
    board_cards: &[String],
) -> Vec<HandStripStreetDto> {
    let bb_f = h.bb_units.max(1) as f64;
    let focus_seat = Some(focus_seat_idx);

    let street_defs: [(Street, usize, usize); 4] = [
        (Street::Preflop, 0, 0),
        (Street::Flop, 0, 3),
        (Street::Turn, 3, 4),
        (Street::River, 4, 5),
    ];

    let mut out = Vec::with_capacity(4);
    let mut last_pot_units: i64 = h.splash_units.max(0);
    let mut saw_straddle = false;

    for (st, c_start, c_end) in street_defs {
        let cards: Vec<String> = if c_end > c_start && board_cards.len() >= c_end {
            board_cards[c_start..c_end].to_vec()
        } else {
            Vec::new()
        };

        let mut actions = Vec::new();
        let mut street_pot_units: Option<i64> = None;
        let mut hero_eff_attached = false;
        let mut first_aggr_idx: Option<(usize, i32)> = None;

        for ev in events {
            if Street::from_u8(ev.street) != st {
                continue;
            }
            let act = ActionKind::from_u8(ev.action);
            if act == ActionKind::UncalledReturn {
                last_pot_units = (last_pot_units - ev.amount.max(0)).max(0);
                continue;
            }
            if act == ActionKind::SplashDrop {
                last_pot_units = last_pot_units.saturating_add(ev.amount.max(0));
                continue;
            }
            if matches!(
                act,
                ActionKind::PostAnte
                    | ActionKind::PostSb
                    | ActionKind::PostBb
                    | ActionKind::PostDead
                    | ActionKind::PostStraddle
                    | ActionKind::PostAutoAllin
            ) {
                if act == ActionKind::PostStraddle {
                    saw_straddle = true;
                }
                last_pot_units = last_pot_units.max(ev.pot_before + ev.amount);
                continue;
            }
            if !matches!(
                act,
                ActionKind::Fold
                    | ActionKind::Check
                    | ActionKind::Call
                    | ActionKind::Bet
                    | ActionKind::Raise
                    | ActionKind::AllIn
            ) {
                continue;
            }

            if street_pot_units.is_none() {
                let p = if ev.street_initial_pot > 0 {
                    ev.street_initial_pot
                } else {
                    ev.pot_before
                };
                street_pot_units = Some(p);
            }
            last_pot_units = ev.pot_before + ev.amount;

            let is_hero = focus_seat.is_some_and(|fs| fs == ev.actor_seat);
            // On preflop skip routine folds by non-focus players (keeps strip tight like H2N3!)
            if st == Street::Preflop && act == ActionKind::Fold && !is_hero {
                continue;
            }

            let is_allin = act == ActionKind::AllIn
                || (ev.flags & (ev_flags::STRICT_ALLIN | ev_flags::EFFECTIVE_ALLIN)) != 0;
            let amt_bb = (ev.amount as f64) / bb_f;
            let tot_bb = (if ev.total_street_bet > 0 {
                ev.total_street_bet
            } else {
                ev.amount
            } as f64)
                / bb_f;

            let (code, kind) = match act {
                ActionKind::Fold => ("F".to_string(), "fold"),
                ActionKind::Check => ("X".to_string(), "check"),
                ActionKind::Call => (
                    format!("C{}", fmt_strip_bb(amt_bb)),
                    if is_allin { "allin" } else { "call" },
                ),
                ActionKind::Bet => (
                    format!("B{}", fmt_strip_bb(amt_bb)),
                    if is_allin { "allin" } else { "bet" },
                ),
                ActionKind::Raise => (
                    format!("R{}", fmt_strip_bb(tot_bb)),
                    if is_allin { "allin" } else { "raise" },
                ),
                ActionKind::AllIn => {
                    let prefix = if ev.total_street_bet > ev.amount && ev.amount > 0 {
                        "R"
                    } else {
                        "B"
                    };
                    (format!("{prefix}{}", fmt_strip_bb(tot_bb)), "allin")
                }
                _ => continue,
            };

            // Effective stack at street start (include already posted blinds/street bet before this decision)
            let pre_commit = (ev.total_street_bet - ev.amount).max(0);
            let eff_units = if st == Street::Preflop {
                ev.eff_stack_at_decision.saturating_add(pre_commit)
            } else {
                ev.eff_stack_at_decision
            };
            let eff_val = if eff_units > 0 {
                Some(((eff_units as f64) / bb_f).round().max(1.0) as i32)
            } else {
                None
            };

            let mut eff_bb = None;
            if is_hero
                && !hero_eff_attached
                && matches!(
                    act,
                    ActionKind::Bet | ActionKind::Raise | ActionKind::Call | ActionKind::AllIn
                )
            {
                eff_bb = eff_val;
                if eff_bb.is_some() {
                    hero_eff_attached = true;
                }
            } else if first_aggr_idx.is_none()
                && matches!(act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
            {
                if let Some(v) = eff_val {
                    first_aggr_idx = Some((actions.len(), v));
                }
            }

            actions.push(HandStripActionDto {
                code,
                kind,
                is_hero,
                eff_bb,
                is_allin,
            });
        }

        // If Hero didn't bet/raise/call on this street, fall back to attaching eff_bb on the first aggressor
        if !hero_eff_attached {
            if let Some((idx, v)) = first_aggr_idx {
                if let Some(slot) = actions.get_mut(idx) {
                    slot.eff_bb = Some(v);
                }
            }
        }

        if st == Street::Preflop && actions.is_empty() {
            actions.push(HandStripActionDto {
                code: if saw_straddle {
                    "STR".to_string()
                } else {
                    "Walk".to_string()
                },
                kind: "check",
                is_hero: true,
                eff_bb: None,
                is_allin: false,
            });
        }

        if st != Street::Preflop && cards.is_empty() && actions.is_empty() {
            continue;
        }
        let pot_bb = if st == Street::Preflop {
            None
        } else {
            let p_u = street_pot_units.unwrap_or(last_pot_units);
            if p_u > 0 {
                Some(((p_u as f64) / bb_f).round().max(1.0) as i32)
            } else {
                None
            }
        };

        out.push(HandStripStreetDto {
            street: street_str(st),
            cards,
            pot_bb,
            actions,
        });
    }

    out
}

fn action_kind_slug(a: ActionKind) -> &'static str {
    match a {
        ActionKind::Fold => "fold",
        ActionKind::Check => "check",
        ActionKind::Call => "call",
        ActionKind::Bet => "bet",
        ActionKind::Raise => "raise",
        ActionKind::AllIn => "allin",
        ActionKind::PostSb => "post_sb",
        ActionKind::PostBb => "post_bb",
        ActionKind::PostAnte => "post_ante",
        ActionKind::PostDead => "post_dead",
        ActionKind::PostStraddle => "post_straddle",
        ActionKind::PostAutoAllin => "post_auto_allin",
        ActionKind::UncalledReturn => "uncalled_return",
        ActionKind::Collect => "collect",
        ActionKind::Show => "show",
        ActionKind::Muck => "muck",
        ActionKind::CashOut => "cash_out",
        ActionKind::SplashDrop => "splash_drop",
        ActionKind::ObserverEnter => "observer_enter",
        ActionKind::ObserverSitDown => "observer_sit_down",
        ActionKind::ObserverBuyin => "observer_buyin",
        ActionKind::Unknown => "unknown",
    }
}

fn enrich_drilldown_entry(
    db: &Database,
    e: DrilldownEntry,
    ev_pending: bool,
) -> ApiResult<DrilldownHandDto> {
    let player_name = db
        .player_name_owned(e.player_id)
        .map(|(_, n)| n)
        .unwrap_or_else(|| format!("Player #{}", e.player_id));

    let mut hole_cards = Vec::with_capacity(e.hole_len as usize);
    for i in 0..(e.hole_len as usize).min(6) {
        let c = Card(e.hole_cards[i]);
        if c.is_valid() {
            hole_cards.push(c.to_string());
        }
    }

    // Read board cards + compact H2N3 one-line action timeline via O(1) segment lookup & bounded-LRU
    // event reader (`try_with_hand_events` — ZERO permanent OnceLock RAM pinning at 500M scale!)
    let mut board_cards = Vec::new();
    let mut timeline = Vec::new();
    if let Some(seg) = db.segment_by_id(e.segment_id) {
        if let Some(h) = seg.hand(e.hand_local_idx) {
            let len = (h.board_lens[0] as usize).min(5);
            for i in 0..len {
                let c = Card(h.boards[i]);
                if c.is_valid() {
                    board_cards.push(c.to_string());
                }
            }
            let bc_ref = &board_cards;
            timeline = seg.try_with_hand_events(h, |events| {
                build_hand_strip_timeline(h, events, e.seat_idx, bc_ref)
            })?;
        }
    }

    Ok(DrilldownHandDto {
        hand_uid: e.hand_uid,
        player_id: e.player_id,
        player_name,
        timestamp_utc: e.timestamp_utc,
        room: e.room.as_str().to_string(),
        position: e.position.as_str().to_string(),
        hole_cards,
        board_cards,
        combo_label: e.combo_169.map(combo_169_label),
        postflop_category: e.postflop_category.map(|c| postflop_category_str(c).to_string()),
        street: e.street.map(|s| street_str(s).to_string()),
        action: e.action.map(|a| action_kind_slug(a).to_string()),
        sizing_bp: e.sizing_bp,
        net_bb: e.net_bb,
        ev_net_bb: (!ev_pending).then_some(e.ev_net_bb),
        ev_from_node_bb: (!ev_pending).then_some(e.ev_from_node_bb),
        is_action: e.is_action,
        timeline,
    })
}

// ============================================================================
// POST /api/stats/inspect (1-Click Cell Inspector)
// ============================================================================

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectStatRequest {
    #[serde(default)]
    pub popup_id: Option<i64>,
    pub stat_id: String,
    #[serde(default)]
    pub subject: SubjectSpec,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub hand_set: Option<String>,
    #[serde(default)]
    pub minus_stat_id: Option<String>,
    #[serde(default)]
    pub minus_hand_set: Option<String>,
    #[serde(default)]
    pub sizing_basis: Option<String>,
    #[serde(default)]
    pub bucket_index: Option<usize>,
    #[serde(default)]
    pub bucket_indices: Option<Vec<usize>>,
    #[serde(default)]
    pub combo_169: Option<u8>,
    #[serde(default)]
    pub combo_label: Option<String>,
    #[serde(default)]
    pub combo_169s: Option<Vec<u8>>,
    #[serde(default)]
    pub combo_labels: Option<Vec<String>>,
    #[serde(default)]
    pub postflop_category: Option<String>,
    #[serde(default)]
    pub hand_class_slot: Option<u8>,
    #[serde(default)]
    pub hand_class_slots: Option<Vec<u8>>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
    /// When `true`, filters ONLY the returned hand list to hands with known hero hole cards
    /// (preserves exact full-sample stat value, sizing histograms, and diagrams).
    #[serde(default)]
    pub only_with_hole_cards: bool,
    /// Explicit sizing direction when `bucket_index` is set (`true` = facing villain bet, `false` = hero own bet).
    #[serde(default)]
    pub is_facing_bet: Option<bool>,
    /// When `true`, skips full-DB sizing/13x13 distribution scan and only fetches matching hands (<5 ms on 1M+ pools).
    #[serde(default)]
    pub hands_only: bool,
}

#[derive(Clone, Serialize)]
pub struct FcrDto {
    pub fold: u64,
    pub call: u64,
    pub raise: u64,
    pub total: u64,
    pub fold_pct: Option<f64>,
    pub call_pct: Option<f64>,
    pub raise_pct: Option<f64>,
}

impl FcrDto {
    fn from_counts(c: FcrCounts) -> Self {
        let total = c.total();
        let pct = |v: u64| {
            if total > 0 {
                Some((v as f64) * 100.0 / (total as f64))
            } else {
                None
            }
        };
        Self {
            fold: c.fold,
            call: c.call,
            raise: c.raise,
            total,
            fold_pct: pct(c.fold),
            call_pct: pct(c.call),
            raise_pct: pct(c.raise),
        }
    }
}

#[derive(Clone, Serialize)]
pub struct BxDto {
    pub bet: u64,
    pub check: u64,
    pub total: u64,
    pub bet_pct: Option<f64>,
    pub check_pct: Option<f64>,
}

impl BxDto {
    fn from_counts(c: BxCounts) -> Self {
        let total = c.total();
        let pct = |v: u64| {
            if total > 0 {
                Some((v as f64) * 100.0 / (total as f64))
            } else {
                None
            }
        };
        Self {
            bet: c.bet,
            check: c.check,
            total,
            bet_pct: pct(c.bet),
            check_pct: pct(c.check),
        }
    }
}

#[derive(Clone, Serialize)]
pub struct StrengthBarSegmentDto {
    pub slot: u8,
    pub key: &'static str,
    pub label: &'static str,
    pub color: &'static str,
    pub is_weak: bool,
    pub count: u64,
    pub pct: f64,
}

fn build_strength_segments(counts: &[u64; H2N_STRENGTH_SLOTS], total: u64) -> Vec<StrengthBarSegmentDto> {
    if total == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (i, &c) in counts.iter().enumerate() {
        if c == 0 {
            continue;
        }
        let (key, label, color, is_weak) = H2N_STRENGTH_META[i];
        out.push(StrengthBarSegmentDto {
            slot: i as u8,
            key,
            label,
            color,
            is_weak,
            count: c,
            pct: (c as f64) * 100.0 / (total as f64),
        });
    }
    out
}

#[derive(Clone, Serialize)]
pub struct SizingBucketDto {
    pub index: usize,
    pub label: String,
    pub lo_bp: i64,
    pub hi_bp: Option<i64>,
    pub count: u64,
    pub opps: u64,
    pub action_pct: Option<f64>,
    pub share_of_street: Option<f64>,
    pub share_of_opps: Option<f64>,
    pub ev_from_node_bb_sum: Option<f64>,
    pub ev_from_node_bb_mean: Option<f64>,
    pub net_bb_sum: f64,
    pub mean_size_bp: Option<f64>,
    pub min_size_bp: Option<i64>,
    pub max_size_bp: Option<i64>,
    pub known_strength_count: u64,
    pub weak_pct: Option<f64>,
    pub strength_segments: Vec<StrengthBarSegmentDto>,
    pub next_villain_fcr: FcrDto,
    pub next_hero_fcr: FcrDto,
    pub next_hero_bx: BxDto,
}

#[derive(Clone, Serialize)]
pub struct SizingHistogramDto {
    pub basis: &'static str,
    pub is_facing_bet: bool,
    pub total_sized_actions: u64,
    pub total_opps: u64,
    pub allin_count: u64,
    pub mean_size_bp: Option<f64>,
    pub min_size_bp: Option<i64>,
    pub max_size_bp: Option<i64>,
    pub buckets: Vec<SizingBucketDto>,
}

#[derive(Clone, Serialize)]
pub struct MatrixCellDto {
    pub combo_index: u8,
    pub label: String,
    pub opps: u64,
    pub actions: u64,
    pub fold: u64,
    pub check: u64,
    pub call: u64,
    pub bet_raise: u64,
    pub allin: u64,
    pub action_pct: Option<f64>,
    pub ev_bb_sum: Option<f64>,
    pub ev_bb_mean: Option<f64>,
    pub action_ev_bb_mean: Option<f64>,
    pub miss_ev_bb_mean: Option<f64>,
    pub net_bb_sum: f64,
}

#[derive(Clone, Serialize)]
pub struct Matrix13x13Dto {
    pub known_hands: u64,
    pub unknown_hands: u64,
    pub cells: Vec<MatrixCellDto>,
}

#[derive(Clone, Serialize)]
pub struct CategoryBucketDto {
    pub category: &'static str,
    pub label: String,
    pub count: u64,
    pub actions: u64,
    pub fold: u64,
    pub check: u64,
    pub call: u64,
    pub bet_raise: u64,
    pub allin: u64,
    pub action_pct: Option<f64>,
    pub ev_bb_sum: Option<f64>,
    pub ev_bb_mean: Option<f64>,
    pub action_ev_bb_mean: Option<f64>,
    pub miss_ev_bb_mean: Option<f64>,
    pub net_bb_sum: f64,
}

#[derive(Clone, Serialize)]
pub struct PostflopCategoriesDto {
    pub classified_count: u64,
    pub unclassified_count: u64,
    pub categories: Vec<CategoryBucketDto>,
}

#[derive(Clone, Serialize)]
pub struct DrilldownHandsPageDto {
    pub stat_id: String,
    pub set: &'static str,
    pub minus_stat_id: Option<String>,
    pub resolved_dependency_stats: Vec<String>,
    pub total_count: u64,
    pub total_is_lower_bound: bool,
    pub limit: usize,
    pub offset: usize,
    pub items: Vec<DrilldownHandDto>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ev_pending: bool,
}

#[derive(Clone, Serialize)]
pub struct PostflopDiagramClassDto {
    pub slot: u8,
    pub key: String,
    pub label: String,
    pub color: String,
    pub is_weak: bool,
    pub count: u64,
    pub share_pct: Option<f64>,
    pub ev_from_node_bb_sum: Option<f64>,
    pub ev_from_node_bb_mean: Option<f64>,
    pub net_bb_sum: f64,
    pub net_bb_mean: Option<f64>,
}

#[derive(Clone, Serialize)]
pub struct PostflopDiagramDto {
    pub classified_count: u64,
    pub unclassified_count: u64,
    pub classes: Vec<PostflopDiagramClassDto>,
}

#[derive(Clone, Serialize)]
pub struct ExtendedStatDto {
    pub won_hand_pct: Option<f64>,
    pub won_hand_cases: u64,
    pub went_to_sd_pct: Option<f64>,
    pub went_to_sd_cases: u64,
    pub won_at_sd_pct: Option<f64>,
    pub won_at_sd_cases: u64,
    pub known_strength_count: u64,
    pub weak_pct: Option<f64>,
    pub weak_ev_bb_mean: Option<f64>,
    pub strength_segments: Vec<StrengthBarSegmentDto>,
    pub next_villain_fcr: FcrDto,
    pub next_hero_fcr: FcrDto,
    pub next_hero_bx: BxDto,
}

#[derive(Clone, Serialize)]
pub struct ExpressionComponentDto {
    pub stat_id: String,
    pub label: String,
    pub display: String,
    pub value: Option<f64>,
    pub actions: u64,
    pub opps: u64,
    pub no_data: bool,
}

#[derive(Clone, Serialize)]
pub struct InspectStatResponse {
    pub stat_scope: &'static str,
    pub stat_skipped: bool,
    pub stat: StatSummaryDto,
    pub extended: ExtendedStatDto,
    pub histograms: Vec<SizingHistogramDto>,
    pub matrix: Matrix13x13Dto,
    pub categories: PostflopCategoriesDto,
    pub postflop_diagram: PostflopDiagramDto,
    pub hands: DrilldownHandsPageDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expression_formula: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expression_components: Vec<ExpressionComponentDto>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ev_pending: bool,
}

pub fn looks_like_h2n_stat_id(raw_id: &str) -> bool {
    let lower = raw_id.trim().to_ascii_lowercase();
    lower.starts_with("h2n_f_")
        || lower.starts_with("h2n_e_")
        || lower.starts_with("h2n:")
        || raw_id.trim().parse::<i32>().is_ok()
}

fn infer_stat_metric_and_decimals(registry: &StatRegistry, stat_id: &str) -> (&'static str, usize) {
    match registry.get(stat_id) {
        Some(StatDef::Plain(p)) => match p.value_mode {
            StatValueMode::Count => ("count", 0),
            StatValueMode::Mean { .. } => ("raw_number", 2),
            StatValueMode::Frequency => ("frequency_pct", 1),
        },
        Some(StatDef::Expression(_)) => ("raw_number", 2),
        None => ("frequency_pct", 1),
    }
}

fn build_empty_matrix_dto(ev_pending: bool) -> Matrix13x13Dto {
    let empty = Matrix13x13::empty();
    Matrix13x13Dto {
        known_hands: 0,
        unknown_hands: 0,
        cells: empty
            .cells
            .iter()
            .map(|c| MatrixCellDto {
                combo_index: c.combo_index,
                label: c.label.clone(),
                opps: 0,
                actions: 0,
                fold: 0,
                check: 0,
                call: 0,
                bet_raise: 0,
                allin: 0,
                action_pct: None,
                ev_bb_sum: (!ev_pending).then_some(0.0),
                ev_bb_mean: None,
                action_ev_bb_mean: None,
                miss_ev_bb_mean: None,
                net_bb_sum: 0.0,
            })
            .collect(),
    }
}

fn build_empty_categories_dto(ev_pending: bool) -> PostflopCategoriesDto {
    let empty = PostflopCategoryBreakdown::empty();
    let cat_order = [5usize, 4, 3, 2, 1, 0];
    let categories = cat_order
        .into_iter()
        .map(|idx| {
            let cb = &empty.categories[idx];
            CategoryBucketDto {
                category: postflop_category_str(cb.category),
                label: cb.label.clone(),
                count: 0,
                actions: 0,
                fold: 0,
                check: 0,
                call: 0,
                bet_raise: 0,
                allin: 0,
                action_pct: None,
                ev_bb_sum: (!ev_pending).then_some(0.0),
                ev_bb_mean: None,
                action_ev_bb_mean: None,
                miss_ev_bb_mean: None,
                net_bb_sum: 0.0,
            }
        })
        .collect();
    PostflopCategoriesDto {
        classified_count: 0,
        unclassified_count: 0,
        categories,
    }
}

fn stat_scope_slug(scope: StatScope) -> &'static str {
    match scope {
        StatScope::Preflop => "preflop",
        StatScope::Flop => "flop",
        StatScope::Turn => "turn",
        StatScope::River => "river",
        StatScope::Postflop => "postflop",
        StatScope::Hand => "hand",
        StatScope::AnyDecision => "any",
    }
}

fn build_empty_extended_dto() -> ExtendedStatDto {
    ExtendedStatDto {
        won_hand_pct: None,
        won_hand_cases: 0,
        went_to_sd_pct: None,
        went_to_sd_cases: 0,
        won_at_sd_pct: None,
        won_at_sd_cases: 0,
        known_strength_count: 0,
        weak_pct: None,
        weak_ev_bb_mean: None,
        strength_segments: Vec::new(),
        next_villain_fcr: FcrDto::from_counts(FcrCounts::default()),
        next_hero_fcr: FcrDto::from_counts(FcrCounts::default()),
        next_hero_bx: BxDto::from_counts(BxCounts::default()),
    }
}

fn build_postflop_diagram_dto(diag: &PostflopDiagram19, ev_pending: bool) -> PostflopDiagramDto {
    let total = diag.classified_count;
    let classes = diag
        .classes
        .iter()
        .map(|c| PostflopDiagramClassDto {
            slot: c.slot,
            key: c.key.clone(),
            label: c.label.clone(),
            color: c.color.clone(),
            is_weak: c.is_weak,
            count: c.count,
            share_pct: if total > 0 {
                Some((c.count as f64) * 100.0 / (total as f64))
            } else {
                None
            },
            ev_from_node_bb_sum: (!ev_pending).then_some(c.ev_from_node_bb_sum),
            ev_from_node_bb_mean: if !ev_pending && c.count > 0 {
                Some(c.ev_from_node_bb_sum / (c.count as f64))
            } else {
                None
            },
            net_bb_sum: c.net_bb_sum,
            net_bb_mean: if c.count > 0 {
                Some(c.net_bb_sum / (c.count as f64))
            } else {
                None
            },
        })
        .collect();
    PostflopDiagramDto {
        classified_count: diag.classified_count,
        unclassified_count: diag.unclassified_count,
        classes,
    }
}

fn build_h2n_distribution_request(
    sizing: &crate::state::SizingBucketsConfig,
) -> CellDistributionRequest {
    let pot_buckets = sizing.to_postflop_buckets();
    let bb_buckets = sizing.to_preflop_bb_buckets();
    CellDistributionRequest {
        histograms: vec![
            HistogramSpec::custom(SizingBasis::AmountToPot, pot_buckets.clone()),
            HistogramSpec::custom(SizingBasis::AmountToInitialPot, pot_buckets.clone()),
            HistogramSpec::default_for(SizingBasis::AmountToPrevAction),
            HistogramSpec::custom(SizingBasis::PlPotPct, pot_buckets),
            HistogramSpec::custom(SizingBasis::InBB, bb_buckets),
        ],
        max_sample_hands: 64,
        histogram_actions_only: true,
    }
}

fn collect_expression_eval_ids(
    registry: &pd_stats::StatRegistry,
    root_id: &str,
    expr_def: &ExpressionStatDef,
    limit: usize,
) -> Vec<String> {
    let direct_refs = expr_def.referenced_stat_ids().unwrap_or_default();
    let mut eval_ids: Vec<String> = vec![root_id.to_string()];
    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::from([root_id.to_ascii_lowercase()]);
    for r in &direct_refs {
        if let Some(rid) = resolve_stat_id_in_registry(registry, r) {
            if seen.insert(rid.to_ascii_lowercase()) && eval_ids.len() < limit {
                eval_ids.push(rid);
            }
        }
    }
    eval_ids
}

fn build_expression_components(
    registry: &pd_stats::StatRegistry,
    eval_ids: &[String],
    res_map: &std::collections::HashMap<String, pd_stats::StatResult>,
) -> Vec<ExpressionComponentDto> {
    let mut components = Vec::new();
    for cid in eval_ids.iter().skip(1) {
        if let Some(cr) = res_map.get(cid) {
            let (cm, cd) = infer_stat_metric_and_decimals(registry, cid);
            let cdto = StatSummaryDto::from_result(cr, cm, cd);
            let label = match registry.get(cid) {
                Some(StatDef::Plain(p)) if !p.description.is_empty() => p.description.clone(),
                Some(StatDef::Expression(e)) if !e.description.is_empty() => e.description.clone(),
                _ => cid.clone(),
            };
            components.push(ExpressionComponentDto {
                stat_id: cid.clone(),
                label,
                display: cdto.display,
                value: cdto.value,
                actions: cdto.actions,
                opps: cdto.opps,
                no_data: cdto.no_data,
            });
        }
    }
    components
}

pub async fn inspect_stat(
    State(state): State<Arc<AppState>>,
    Json(req): Json<InspectStatRequest>,
) -> ApiResult<Json<InspectStatResponse>> {
    let (db_path, db_arc) = state.active_db()?;
    let db_path_str = db_path.display().to_string();
    let state_cl = state.clone();

    let hand_set = match req.hand_set.as_deref() {
        Some(s) if !s.trim().is_empty() => parse_hand_set(s)?,
        _ => HandSet::Action,
    };
    let minus_hand_set = match req.minus_hand_set.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(parse_hand_set(s)?),
        _ => None,
    };
    let sizing_basis_opt = match req.sizing_basis.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(parse_sizing_basis(s)?),
        _ => None,
    };
    let (combo_opt, combo_mask_opt) = resolve_combo_mask(
        req.combo_169,
        req.combo_label.as_deref(),
        req.combo_169s.as_deref(),
        req.combo_labels.as_deref(),
    )?;
    let cat_opt = match req.postflop_category.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(parse_postflop_category(s)?),
        _ => None,
    };
    let max_limit = if req.hands_only { 50_000 } else { 2000 };
    let limit = req.limit.unwrap_or(50).clamp(1, max_limit);
    let offset = req.offset.unwrap_or(0);
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("stat inspect cancelled by client"));
    }

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<InspectStatResponse> {
        let _permit = permit;
        let is_aborted = || client_cancelled.load(Ordering::Relaxed);
        if is_aborted() {
            return Err(ApiError::cancelled("stat inspect cancelled by client"));
        }
        state_cl.sync_external_config_changes();
        let start_epoch = state_cl.cache_epoch.load(Ordering::Acquire);
        // Resolve the compiled popup registry (supports ALL H2N3 popup filters & expressions,
        // canonical stats, and saved custom stats — even if caller omitted `popup_id` for an H2N3 stat!).
        let cached_popup = match req.popup_id {
            Some(pid) => Some(state_cl.load_cached_popup(pid)?),
            None if looks_like_h2n_stat_id(&req.stat_id) => {
                state_cl.find_popup_for_stat(&req.stat_id)?
            }
            None => None,
        };
        let fallback_registry;
        let registry: &StatRegistry = match cached_popup.as_deref() {
            Some(cp) => &cp.registry,
            None => {
                fallback_registry = state_cl.build_registry_with_custom_stats();
                &fallback_registry
            }
        };

        let resolved_stat_id = resolve_stat_id_in_registry(registry, &req.stat_id)
            .ok_or_else(|| ApiError::bad_request(format!("unknown stat '{}'", req.stat_id)))?;
        let resolved_minus_id = match req
            .minus_stat_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(mid) => Some(
                resolve_stat_id_in_registry(registry, mid)
                    .ok_or_else(|| ApiError::bad_request(format!("unknown minus_stat '{mid}'")))?,
            ),
            None => None,
        };

        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let db_sig = db.db_snapshot_sig();
        state_cl.update_cached_db_meta(&db_path, db.fast_live_hand_count(), Some(db_sig.clone()));
        let (subject, _label) = resolve_subject_global(&state_cl, &db, &req.subject)?;
        let qf = build_query_filter(req.filter.as_ref())?;
        let sizing_cfg = state_cl.sizing_buckets();
        let active_basis = sizing_basis_opt.unwrap_or(SizingBasis::AmountToPot);
        let mut bucket_mask = 0u32;
        if let Some(b) = req.bucket_index.filter(|&i| i < 32) {
            bucket_mask |= 1u32 << b;
        }
        if let Some(ref bs) = req.bucket_indices {
            for &b in bs {
                if b < 32 {
                    bucket_mask |= 1u32 << b;
                }
            }
        }
        let bucket_mask_opt = (bucket_mask != 0).then_some(bucket_mask);
        let bucket_single_opt = if bucket_mask.count_ones() == 1 {
            Some(bucket_mask.trailing_zeros() as usize)
        } else {
            None
        };

        let mut slot_mask = 0u32;
        if let Some(s) = req.hand_class_slot.filter(|&s| (s as usize) < H2N_STRENGTH_SLOTS) {
            slot_mask |= 1u32 << s;
        }
        if let Some(ref ss) = req.hand_class_slots {
            for &s in ss {
                if (s as usize) < H2N_STRENGTH_SLOTS {
                    slot_mask |= 1u32 << s;
                }
            }
        }
        let slot_mask_opt = (slot_mask != 0).then_some(slot_mask);
        let hand_class_slot_clean = if slot_mask.count_ones() == 1 {
            Some(slot_mask.trailing_zeros() as u8)
        } else {
            None
        };
        let popup_ver = cached_popup.as_deref().map(|cp| (cp.popup_id, cp.updated_at));

        let inspect_cache_key = serde_json::to_string(&(
            &db_path_str,
            &db_sig,
            popup_ver,
            &resolved_stat_id,
            &resolved_minus_id,
            &subject,
            &qf,
            (
                hand_set_str(hand_set),
                minus_hand_set.map(hand_set_str),
                sizing_basis_str(active_basis),
                bucket_single_opt,
                bucket_mask_opt,
                combo_opt,
                combo_mask_opt,
                cat_opt.map(postflop_category_str),
                hand_class_slot_clean,
                slot_mask_opt,
                req.only_with_hole_cards,
                req.is_facing_bet,
            ),
            (&sizing_cfg, limit, offset, req.hands_only),
        ))
        .unwrap_or_default();

        if let Ok(mut icache) = state_cl.inspect_stat_cache.lock() {
            if let Some(hit) = icache.get(&inspect_cache_key) {
                return Ok(hit);
            }
        }

        let (metric, decimals) = infer_stat_metric_and_decimals(registry, &resolved_stat_id);
        // Reuse only decoded events from the popup. Each inspector query
        // still applies its own filters, sizing and hand-set selection.
        let event_cache = cached_popup.as_ref().map(|_| &state_cl.popup_events);

        // Check if this is an expression stat without any plain stat dependency (e.g. constant H2N3 stub)
        let has_plain_deps = match registry.get(&resolved_stat_id) {
            Some(StatDef::Expression(_)) => registry
                .resolve_plain_dependencies(&resolved_stat_id)
                .map(|d| !d.is_empty())
                .unwrap_or(false),
            _ => true,
        };

        if !has_plain_deps {
            let results = StatEngine::compute_cancellable(
                &db,
                registry,
                &subject,
                &qf,
                &[resolved_stat_id.as_str()],
                &is_aborted,
            )?;
            let stat_res = results
                .get(&resolved_stat_id)
                .ok_or_else(|| ApiError::internal("expression stat produced no result"))?;
            let ev_pending = db.has_ev_overlay_backfill_pending() || stat_res.ev_pending;
            return Ok(InspectStatResponse {
                stat_scope: "hand",
                stat_skipped: false,
                stat: StatSummaryDto::from_result(stat_res, metric, decimals),
                extended: build_empty_extended_dto(),
                histograms: Vec::new(),
                matrix: build_empty_matrix_dto(ev_pending),
                categories: build_empty_categories_dto(ev_pending),
                postflop_diagram: build_postflop_diagram_dto(&PostflopDiagram19::empty(), ev_pending),
                hands: DrilldownHandsPageDto {
                    stat_id: resolved_stat_id,
                    set: hand_set_str(hand_set),
                    minus_stat_id: resolved_minus_id,
                    resolved_dependency_stats: Vec::new(),
                    total_count: 0,
                    total_is_lower_bound: false,
                    limit,
                    offset,
                    items: Vec::new(),
                    ev_pending,
                },
                expression_formula: None,
                expression_components: Vec::new(),
                ev_pending,
            });
        }

        let custom_buckets = if bucket_mask_opt.is_some() {
            match active_basis {
                SizingBasis::AmountToPot
                | SizingBasis::AmountToInitialPot
                | SizingBasis::PlPotPct => Some(sizing_cfg.to_postflop_buckets()),
                SizingBasis::InBB => Some(sizing_cfg.to_preflop_bb_buckets()),
                SizingBasis::AmountToPrevAction => None,
            }
        } else {
            None
        };

        let mut dd_filter = DrilldownFilter {
            sizing_basis: Some(active_basis),
            bucket_index: bucket_single_opt,
            bucket_index_mask: bucket_mask_opt,
            custom_buckets,
            combo_169: combo_opt,
            combo_169_mask: combo_mask_opt,
            postflop_category: cat_opt,
            hand_class_slot: hand_class_slot_clean,
            hand_class_slot_mask: slot_mask_opt,
            only_with_hole_cards: req.only_with_hole_cards,
            is_facing_bet: req.is_facing_bet,
        };

        let minus_pair = resolved_minus_id
            .as_deref()
            .map(|mid| (mid, minus_hand_set.unwrap_or(hand_set)));

        if req.hands_only {
            let dd = query_stat_hands_with_minus_set_and_cache(
                &db,
                registry,
                &subject,
                &qf,
                &resolved_stat_id,
                hand_set,
                minus_pair,
                &dd_filter,
                limit,
                offset,
                &is_aborted,
                event_cache,
            )?;
            let ev_backfill_pending = db.has_ev_overlay_backfill_pending() || dd.ev_pending;
            let items: Vec<DrilldownHandDto> = dd
                .hands
                .into_iter()
                .map(|e| enrich_drilldown_entry(&db, e, ev_backfill_pending))
                .collect::<ApiResult<Vec<_>>>()?;
            let hands_only_scope = match registry.get(&resolved_stat_id) {
                Some(StatDef::Plain(p)) => stat_scope_slug(p.scope),
                Some(StatDef::Expression(_)) => "expression",
                None => "hand",
            };
            let empty_stat = StatSummaryDto {
                stat_id: resolved_stat_id,
                actions: 0,
                opps: 0,
                value: None,
                pct: None,
                display: "--".to_string(),
                no_data: true,
                net_bb_total: 0.0,
                ev_net_bb_total: (!ev_backfill_pending).then_some(0.0),
                ev_from_node_bb_total: (!ev_backfill_pending).then_some(0.0),
                ev_from_node_bb_per_action: None,
                net_from_node_bb_total: 0.0,
                net_from_node_bb_per_action: None,
                bb_per_100: None,
                ev_bb_per_100: None,
                won_any_pot: 0,
                went_to_sd: 0,
                won_at_sd: 0,
                ev_pending: ev_backfill_pending,
            };
            let resp = InspectStatResponse {
                stat_scope: hands_only_scope,
                stat_skipped: true,
                stat: empty_stat,
                extended: build_empty_extended_dto(),
                histograms: Vec::new(),
                matrix: build_empty_matrix_dto(ev_backfill_pending),
                categories: build_empty_categories_dto(ev_backfill_pending),
                postflop_diagram: build_postflop_diagram_dto(&PostflopDiagram19::empty(), ev_backfill_pending),
                hands: DrilldownHandsPageDto {
                    stat_id: dd.stat_id,
                    set: hand_set_str(dd.set),
                    minus_stat_id: dd.minus_stat_id,
                    resolved_dependency_stats: dd.resolved_dependency_stats,
                    total_count: dd.total_count,
                    total_is_lower_bound: dd.total_is_lower_bound,
                    limit: dd.limit,
                    offset: dd.offset,
                    items,
                    ev_pending: ev_backfill_pending,
                },
                expression_formula: None,
                expression_components: Vec::new(),
                ev_pending: ev_backfill_pending,
            };
            if state_cl.cache_epoch.load(Ordering::Acquire) == start_epoch {
                if let Ok(mut icache) = state_cl.inspect_stat_cache.lock() {
                    icache.insert(inspect_cache_key, resp.clone());
                }
            }
            return Ok(resp);
        }

        // Composite or transformed expression (e.g. `100 - Value(Fold)`, CL_apx argmin, Attack Preflop, Barr Index):
        // return exact expression value + its direct component breakdown instead of a fake 13x13 matrix!
        if let Some(StatDef::Expression(expr_def)) = registry.get(&resolved_stat_id) {
            let plain_deps = registry
                .resolve_plain_dependencies(&resolved_stat_id)
                .unwrap_or_default();
            if plain_deps.len() > 1 || !is_identity_value_expr(&resolved_stat_id, registry) {
                let eval_ids = collect_expression_eval_ids(registry, &resolved_stat_id, expr_def, 48);
                let refs: Vec<&str> = eval_ids.iter().map(String::as_str).collect();
                let res_map = StatEngine::compute_cancellable_with_cache(
                    &db, registry, &subject, &qf, &refs, &is_aborted, event_cache,
                )?;
                let main_res = res_map.get(&resolved_stat_id).cloned().unwrap_or_else(|| {
                    pd_stats::StatResult::from_expression(resolved_stat_id.clone(), None)
                });
                let stat_dto = StatSummaryDto::from_result(&main_res, metric, decimals);
                let ev_pending = db.has_ev_overlay_backfill_pending() || main_res.ev_pending;
                let components = build_expression_components(registry, &eval_ids, &res_map);
                let resp = InspectStatResponse {
                    stat_scope: "expression",
                    stat_skipped: false,
                    stat: stat_dto,
                    extended: build_empty_extended_dto(),
                    histograms: Vec::new(),
                    matrix: build_empty_matrix_dto(ev_pending),
                    categories: build_empty_categories_dto(ev_pending),
                    postflop_diagram: build_postflop_diagram_dto(&PostflopDiagram19::empty(), ev_pending),
                    hands: DrilldownHandsPageDto {
                        stat_id: resolved_stat_id,
                        set: hand_set_str(hand_set),
                        minus_stat_id: resolved_minus_id,
                        resolved_dependency_stats: plain_deps,
                        total_count: 0,
                        total_is_lower_bound: false,
                        limit,
                        offset,
                        items: Vec::new(),
                        ev_pending,
                    },
                    expression_formula: Some(if expr_def.formula.len() > 4000 {
                        let mut cut = 4000;
                        while cut > 0 && !expr_def.formula.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        format!(
                            "{}\n… (всего {} симв.)",
                            &expr_def.formula[..cut],
                            expr_def.formula.len()
                        )
                    } else {
                        expr_def.formula.clone()
                    }),
                    expression_components: components,
                    ev_pending,
                };
                if state_cl.cache_epoch.load(Ordering::Acquire) == start_epoch {
                    if let Ok(mut icache) = state_cl.inspect_stat_cache.lock() {
                        icache.insert(inspect_cache_key, resp.clone());
                    }
                }
                return Ok(resp);
            }
        }

        // Single-pass inspection: collect the exact newest drilldown hands page INSIDE the same
        // parallel pass as `compute_cell_distribution` whenever no secondary sub-filter is active
        // (eliminates the entire 2nd full-DB scan on every stat click!).
        let can_inline_dd = !dd_filter.has_bucket_filter()
            && !dd_filter.has_combo_filter()
            && dd_filter.postflop_category.is_none()
            && !dd_filter.has_hand_class_slot_filter()
            && minus_pair.is_none();
        let inline_spec = if can_inline_dd {
            Some(InlineDrilldownSpec {
                set: hand_set,
                only_with_hole_cards: dd_filter.only_with_hole_cards,
                sizing_basis: active_basis,
                is_facing_bet: dd_filter.is_facing_bet,
                limit,
                offset,
            })
        } else {
            None
        };

        let (dist, inline_dd_opt) = compute_cell_distribution_with_hands_and_cache(
            &db,
            registry,
            &subject,
            &qf,
            &resolved_stat_id,
            &build_h2n_distribution_request(&sizing_cfg),
            inline_spec.as_ref(),
            &is_aborted,
            event_cache,
        )?;

        // Automatically align drilldown sizing direction with the exact histogram mode computed by `dist`.
        if dd_filter.is_facing_bet.is_none() {
            dd_filter.is_facing_bet = dist
                .histograms
                .iter()
                .find(|h| h.basis == active_basis)
                .or_else(|| dist.histograms.first())
                .map(|h| h.is_facing_bet);
        }

        let dd = match inline_dd_opt {
            Some(dd) => dd,
            None => query_stat_hands_with_minus_set_and_cache(
                &db,
                registry,
                &subject,
                &qf,
                &resolved_stat_id,
                hand_set,
                minus_pair,
                &dd_filter,
                limit,
                offset,
                &is_aborted,
                event_cache,
            )?,
        };

        let ev_pending = dist.ev_pending || db.has_ev_overlay_backfill_pending() || dd.ev_pending;
        let stat_dto = StatSummaryDto::from_result(&dist.stat, metric, decimals);
        let actions_n = dist.stat.actions;
        let ext = &dist.extended;
        let extended_dto = ExtendedStatDto {
            won_hand_pct: if actions_n > 0 {
                Some((ext.won_hand_cases as f64) * 100.0 / (actions_n as f64))
            } else {
                None
            },
            won_hand_cases: ext.won_hand_cases,
            went_to_sd_pct: if actions_n > 0 {
                Some((ext.went_to_sd_cases as f64) * 100.0 / (actions_n as f64))
            } else {
                None
            },
            went_to_sd_cases: ext.went_to_sd_cases,
            won_at_sd_pct: if ext.went_to_sd_cases > 0 {
                Some((ext.won_at_sd_cases as f64) * 100.0 / (ext.went_to_sd_cases as f64))
            } else {
                None
            },
            won_at_sd_cases: ext.won_at_sd_cases,
            known_strength_count: ext.known_strength_count,
            weak_pct: if ext.known_strength_count > 0 {
                Some((ext.weak_count as f64) * 100.0 / (ext.known_strength_count as f64))
            } else {
                None
            },
            weak_ev_bb_mean: if !ev_pending && ext.weak_count > 0 {
                Some(ext.weak_ev_bb_sum / (ext.weak_count as f64))
            } else {
                None
            },
            strength_segments: build_strength_segments(&ext.strength_counts, ext.known_strength_count),
            next_villain_fcr: FcrDto::from_counts(ext.next_villain_fcr),
            next_hero_fcr: FcrDto::from_counts(ext.next_hero_fcr),
            next_hero_bx: BxDto::from_counts(ext.next_hero_bx),
        };

        let histograms: Vec<SizingHistogramDto> = dist
            .histograms
            .into_iter()
            .map(|h| SizingHistogramDto {
                basis: sizing_basis_str(h.basis),
                is_facing_bet: h.is_facing_bet,
                total_sized_actions: h.total_sized_actions,
                total_opps: h.total_opps,
                allin_count: h.allin_count,
                mean_size_bp: h.mean_size_bp,
                min_size_bp: h.min_size_bp,
                max_size_bp: h.max_size_bp,
                buckets: h
                    .buckets
                    .into_iter()
                    .map(|b| SizingBucketDto {
                        index: b.index,
                        label: b.label,
                        lo_bp: b.lo_bp,
                        hi_bp: b.hi_bp,
                        count: b.count,
                        opps: b.opps,
                        action_pct: b.action_pct,
                        share_of_street: b.share_of_street,
                        share_of_opps: b.share_of_opps,
                        ev_from_node_bb_mean: if !ev_pending && b.count > 0 {
                            Some(b.ev_from_node_bb_sum / (b.count as f64))
                        } else {
                            None
                        },
                        ev_from_node_bb_sum: (!ev_pending).then_some(b.ev_from_node_bb_sum),
                        net_bb_sum: b.net_bb_sum,
                        mean_size_bp: b.mean_size_bp,
                        min_size_bp: b.min_size_bp,
                        max_size_bp: b.max_size_bp,
                        known_strength_count: b.known_strength_count,
                        weak_pct: if b.known_strength_count > 0 {
                            Some((b.weak_count as f64) * 100.0 / (b.known_strength_count as f64))
                        } else {
                            None
                        },
                        strength_segments: build_strength_segments(
                            &b.strength_counts,
                            b.known_strength_count,
                        ),
                        next_villain_fcr: FcrDto::from_counts(b.next_villain_fcr),
                        next_hero_fcr: FcrDto::from_counts(b.next_hero_fcr),
                        next_hero_bx: BxDto::from_counts(b.next_hero_bx),
                    })
                    .collect(),
            })
            .collect();

        let matrix_cells: Vec<MatrixCellDto> = dist
            .matrix
            .cells
            .iter()
            .map(|c| {
                let misses = c.opps.saturating_sub(c.actions);
                MatrixCellDto {
                    combo_index: c.combo_index,
                    label: c.label.clone(),
                    opps: c.opps,
                    actions: c.actions,
                    fold: c.fold,
                    check: c.check,
                    call: c.call,
                    bet_raise: c.bet_raise,
                    allin: c.allin,
                    action_pct: if c.opps > 0 {
                        Some((c.actions as f64) * 100.0 / (c.opps as f64))
                    } else {
                        None
                    },
                    ev_bb_mean: if !ev_pending && c.opps > 0 {
                        Some(c.ev_bb_sum / (c.opps as f64))
                    } else {
                        None
                    },
                    action_ev_bb_mean: if !ev_pending && c.actions > 0 {
                        Some(c.action_ev_bb_sum / (c.actions as f64))
                    } else {
                        None
                    },
                    miss_ev_bb_mean: if !ev_pending && misses > 0 {
                        Some((c.ev_bb_sum - c.action_ev_bb_sum) / (misses as f64))
                    } else {
                        None
                    },
                    ev_bb_sum: (!ev_pending).then_some(c.ev_bb_sum),
                    net_bb_sum: c.net_bb_sum,
                }
            })
            .collect();

        // Order categories from Monster down to Air for natural visual reading
        let cat_order = [5usize, 4, 3, 2, 1, 0];
        let mut categories = Vec::with_capacity(6);
        for idx in cat_order {
            let cb = &dist.categories.categories[idx];
            let misses = cb.count.saturating_sub(cb.actions);
            categories.push(CategoryBucketDto {
                category: postflop_category_str(cb.category),
                label: cb.label.clone(),
                count: cb.count,
                actions: cb.actions,
                fold: cb.fold,
                check: cb.check,
                call: cb.call,
                bet_raise: cb.bet_raise,
                allin: cb.allin,
                action_pct: if cb.count > 0 {
                    Some((cb.actions as f64) * 100.0 / (cb.count as f64))
                } else {
                    None
                },
                ev_bb_mean: if !ev_pending && cb.count > 0 {
                    Some(cb.ev_bb_sum / (cb.count as f64))
                } else {
                    None
                },
                action_ev_bb_mean: if !ev_pending && cb.actions > 0 {
                    Some(cb.action_ev_bb_sum / (cb.actions as f64))
                } else {
                    None
                },
                miss_ev_bb_mean: if !ev_pending && misses > 0 {
                    Some((cb.ev_bb_sum - cb.action_ev_bb_sum) / (misses as f64))
                } else {
                    None
                },
                ev_bb_sum: (!ev_pending).then_some(cb.ev_bb_sum),
                net_bb_sum: cb.net_bb_sum,
            });
        }

        let items: Vec<DrilldownHandDto> = dd
            .hands
            .into_iter()
            .map(|e| enrich_drilldown_entry(&db, e, ev_pending))
            .collect::<ApiResult<Vec<_>>>()?;

        let postflop_diagram_dto = build_postflop_diagram_dto(&dist.postflop_diagram, ev_pending);

        // When drilldown used early-stop pagination with no secondary filters, display exact total from `dist.stat`
        let has_secondary_dd_filter = dd_filter.has_bucket_filter()
            || dd_filter.has_combo_filter()
            || dd_filter.postflop_category.is_some()
            || dd_filter.has_hand_class_slot_filter()
            || dd_filter.only_with_hole_cards
            || minus_pair.is_some();
        let every_decision_list = registry
            .resolve_plain_dependencies(&resolved_stat_id)
            .map(|deps| {
                deps.iter()
                    .any(|d| registry.get_plain(d).is_some_and(|p| p.every_decision))
            })
            .unwrap_or(false);
        let (exact_total, total_is_lower_bound) = if every_decision_list {
            (dd.total_count, dd.total_is_lower_bound)
        } else if !has_secondary_dd_filter {
            let exact = match hand_set {
                HandSet::Action => dist.stat.actions,
                HandSet::Miss => dist.stat.opps.saturating_sub(dist.stat.actions),
                HandSet::Opportunity => dist.stat.opps,
            }
            .max(dd.total_count);
            (exact, false)
        } else {
            (dd.total_count, dd.total_is_lower_bound)
        };

        let resp = InspectStatResponse {
            stat_scope: stat_scope_slug(dist.stat_scope),
            stat_skipped: false,
            stat: stat_dto,
            extended: extended_dto,
            histograms,
            matrix: Matrix13x13Dto {
                known_hands: dist.matrix.known_hands,
                unknown_hands: dist.matrix.unknown_hands,
                cells: matrix_cells,
            },
            categories: PostflopCategoriesDto {
                classified_count: dist.categories.classified_count,
                unclassified_count: dist.categories.unclassified_count,
                categories,
            },
            postflop_diagram: postflop_diagram_dto,
            hands: DrilldownHandsPageDto {
                stat_id: dd.stat_id,
                set: hand_set_str(dd.set),
                minus_stat_id: dd.minus_stat_id,
                resolved_dependency_stats: dd.resolved_dependency_stats,
                total_count: exact_total,
                total_is_lower_bound,
                limit: dd.limit,
                offset: dd.offset,
                items,
                ev_pending,
            },
            expression_formula: None,
            expression_components: Vec::new(),
            ev_pending,
        };
        if state_cl.cache_epoch.load(Ordering::Acquire) == start_epoch {
            if let Ok(mut icache) = state_cl.inspect_stat_cache.lock() {
                icache.insert(inspect_cache_key, resp.clone());
            }
        }
        Ok(resp)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// POST /api/stats/preview (Live Stat Builder Preview)
// ============================================================================

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewStatRequest {
    #[serde(default)]
    pub subject: SubjectSpec,
    #[serde(default, alias = "query")]
    pub filter: Option<FilterSpec>,
    #[serde(default = "default_plain_mode")]
    pub mode: String,
    #[serde(default)]
    pub plain: Option<PlainBuilderSpec>,
    #[serde(default)]
    pub expression: Option<ExpressionBuilderSpec>,
    #[serde(default)]
    pub sample_limit: Option<usize>,
}

fn default_plain_mode() -> String {
    "plain".to_string()
}

#[derive(Serialize)]
pub struct PreviewStatResponse {
    pub eval_ms: f64,
    pub stat: StatSummaryDto,
    #[serde(default)]
    pub is_expression: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expression_components: Vec<ExpressionComponentDto>,
    pub action_hands: Vec<DrilldownHandDto>,
    pub miss_hands: Vec<DrilldownHandDto>,
    pub action_total: u64,
    pub miss_total: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ev_pending: bool,
}

pub async fn preview_stat(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PreviewStatRequest>,
) -> ApiResult<Json<PreviewStatResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let sample_limit = req.sample_limit.unwrap_or(10).clamp(1, 100);
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("stat preview cancelled by client"));
    }
    let state_cl = state.clone();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<PreviewStatResponse> {
        let _permit = permit;
        let is_aborted = || client_cancelled.load(Ordering::Relaxed);
        if is_aborted() {
            return Err(ApiError::cancelled("stat preview cancelled by client"));
        }
        let t0 = Instant::now();
        let mut reg = state_cl.build_registry_with_custom_stats();
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let (subject, _label) = resolve_subject_global(&state_cl, &db, &req.subject)?;
        let qf = build_query_filter(req.filter.as_ref())?;
        let is_expr_mode = matches!(
            req.mode.trim().to_ascii_lowercase().as_str(),
            "expression" | "expr"
        );
        let (stat_id, metric, expr_eval_opt) = if is_expr_mode {
            let espec = req
                .expression
                .as_ref()
                .ok_or_else(|| ApiError::bad_request("expression payload required for mode='expression'"))?;
            let id = espec
                .id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("CUSTOM_EXPR_PREVIEW")
                .to_string();
            let expr_def = ExpressionStatDef::parse(&id, &espec.formula)?;
            state_cl.resolve_h2n_refs_for_formula(&mut reg, &espec.formula);
            let eval_ids = collect_expression_eval_ids(&reg, &id, &expr_def, 48);
            reg.register_expression(expr_def);
            (id, "raw_number", Some(eval_ids))
        } else {
            let pspec = req
                .plain
                .as_ref()
                .ok_or_else(|| ApiError::bad_request("plain payload required for mode='plain'"))?;
            let def = build_plain_stat_from_spec(pspec)?;
            let id = def.id.clone();
            reg.register_plain(def);
            (id, "frequency_pct", None)
        };

        let eval_ids = expr_eval_opt
            .clone()
            .unwrap_or_else(|| vec![stat_id.clone()]);
        let refs: Vec<&str> = eval_ids.iter().map(String::as_str).collect();
        let results =
            StatEngine::compute_cancellable(&db, &reg, &subject, &qf, &refs, &is_aborted)?;
        let res = results
            .get(&stat_id)
            .ok_or_else(|| ApiError::internal("stat preview produced no result"))?;
        let stat_dto = StatSummaryDto::from_result(res, metric, 2);
        let expression_components = if let Some(ref expr_ids) = expr_eval_opt {
            build_expression_components(&reg, expr_ids, &results)
        } else {
            Vec::new()
        };

        let ev_pending = db.has_ev_overlay_backfill_pending() || res.ev_pending;
        let (action_hands, miss_hands, action_total, miss_total) = if is_expr_mode {
            (Vec::new(), Vec::new(), 0, 0)
        } else {
            match query_stat_hands_with_minus_set_cancellable(
                &db,
                &reg,
                &subject,
                &qf,
                &stat_id,
                HandSet::Action,
                None,
                &DrilldownFilter::none(),
                sample_limit,
                0,
                &is_aborted,
            ) {
                Ok(act_dd) => {
                    let miss_dd = query_stat_hands_with_minus_set_cancellable(
                        &db,
                        &reg,
                        &subject,
                        &qf,
                        &stat_id,
                        HandSet::Miss,
                        None,
                        &DrilldownFilter::none(),
                        sample_limit,
                        0,
                        &is_aborted,
                    )?;
                    let act_items = act_dd
                        .hands
                        .into_iter()
                        .map(|e| enrich_drilldown_entry(&db, e, ev_pending))
                        .collect::<ApiResult<Vec<_>>>()?;
                    let miss_items = miss_dd
                        .hands
                        .into_iter()
                        .map(|e| enrich_drilldown_entry(&db, e, ev_pending))
                        .collect::<ApiResult<Vec<_>>>()?;
                    (act_items, miss_items, res.actions, res.opps.saturating_sub(res.actions))
                }
                Err(e @ pd_stats::StatsError::Cancelled) => return Err(e.into()),
                Err(_) => (Vec::new(), Vec::new(), res.actions, res.opps.saturating_sub(res.actions)),
            }
        };

        Ok(PreviewStatResponse {
            eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
            stat: stat_dto,
            is_expression: is_expr_mode,
            expression_components,
            action_hands,
            miss_hands,
            action_total,
            miss_total,
            ev_pending,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// Shared Custom Stats CRUD (`GET/POST /api/stats/custom`, `DELETE /api/stats/custom/{id}`)
// Backed by GlobalConfigStore (shared across ALL .pddb databases)
// ============================================================================

#[derive(Clone, Debug, Serialize)]
pub struct CustomStatDto {
    pub stat_id: String,
    pub name: String,
    pub kind: String,
    pub group: String,
    pub definition: serde_json::Value,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize)]
pub struct ListCustomStatsResponse {
    pub stats: Vec<CustomStatDto>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpsertCustomStatRequest {
    pub stat_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default = "default_plain_mode")]
    pub kind: String,
    #[serde(default = "default_custom_group")]
    pub group: String,
    #[serde(default)]
    pub plain: Option<PlainBuilderSpec>,
    #[serde(default)]
    pub expression: Option<ExpressionBuilderSpec>,
}

fn default_custom_group() -> String {
    "Custom".to_string()
}

fn custom_stat_rec_to_dto(rec: pd_storage::CustomStatRecord) -> CustomStatDto {
    let definition: serde_json::Value =
        serde_json::from_str(&rec.spec_json).unwrap_or_else(|_| serde_json::json!({}));
    let kind = definition
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("plain")
        .to_string();
    CustomStatDto {
        stat_id: rec.stat_id,
        name: rec.name,
        kind,
        group: rec.category,
        definition,
        created_at: rec.created_at,
        updated_at: rec.updated_at,
    }
}

pub async fn list_custom_stats(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ListCustomStatsResponse>> {
    let stats = tokio::task::spawn_blocking(move || -> ApiResult<Vec<CustomStatDto>> {
        state.sync_external_config_changes();
        let cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        let recs = cfg.list_custom_stats(None)?;
        Ok(recs.into_iter().map(custom_stat_rec_to_dto).collect())
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(ListCustomStatsResponse { stats }))
}

pub async fn upsert_custom_stat(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpsertCustomStatRequest>,
) -> ApiResult<Json<CustomStatDto>> {
    let stat_id = req.stat_id.trim().to_string();
    if stat_id.is_empty() {
        return Err(ApiError::bad_request("stat_id cannot be empty"));
    }
    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&stat_id)
        .to_string();
    let kind = match req.kind.trim().to_ascii_lowercase().as_str() {
        "expression" | "expr" => "expression".to_string(),
        "plain" | "" => "plain".to_string(),
        other => {
            return Err(ApiError::bad_request(format!(
                "unknown custom stat kind '{other}' (expected 'plain' or 'expression')"
            )));
        }
    };
    let group = {
        let g = req.group.trim();
        if g.is_empty() {
            "Custom".to_string()
        } else {
            g.to_string()
        }
    };

    let mut plain_opt = req.plain;
    if kind == "plain" {
        if let Some(ref mut p) = plain_opt {
            if p.description.as_deref().is_none_or(|s| s.trim().is_empty()) {
                p.description = Some(name.clone());
            }
        }
    }

    let stored_spec = CustomStatStoredSpec {
        kind,
        plain: plain_opt,
        expression: req.expression,
    };
    let spec_json = serde_json::to_string(&stored_spec)?;

    // A custom stat must never replace one of the public built-in stats (ids are case-insensitive).
    if pd_stats::is_core_builtin_stat_id(&stat_id) {
        return Err(ApiError::bad_request(format!(
            "stat_id '{stat_id}' is a built-in stat id; choose another id"
        )));
    }

    let dto = tokio::task::spawn_blocking(move || -> ApiResult<CustomStatDto> {
        // Validate compiling into registry BEFORE persisting!
        let mut reg = state.build_registry_with_custom_stats();
        compile_custom_stat_spec_into_registry_with_group(&mut reg, &stat_id, &group, &spec_json)?;

        let rec = {
            let mut cfg = state
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.upsert_custom_stat(&stat_id, &name, &group, &spec_json)?
        };
        state.invalidate_popup_caches();
        Ok(custom_stat_rec_to_dto(rec))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(dto))
}

#[derive(Serialize)]
pub struct DeleteCustomStatResponse {
    pub deleted: bool,
    pub stat_id: String,
}

pub async fn delete_custom_stat(
    State(state): State<Arc<AppState>>,
    AxumPath(stat_id): AxumPath<String>,
) -> ApiResult<Json<DeleteCustomStatResponse>> {
    let stat_id_bg = stat_id.clone();
    let deleted = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        let d = {
            let mut cfg = state
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.delete_custom_stat(&stat_id_bg)?
        };
        if d {
            state.invalidate_popup_caches();
        }
        Ok(d)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(DeleteCustomStatResponse { deleted, stat_id }))
}

#[derive(Deserialize, Default)]
pub struct StatDefQuery {
    #[serde(default)]
    pub popup_id: Option<i64>,
}

#[derive(Serialize)]
pub struct StatDefResponse {
    pub id: String,
    pub label: String,
    pub group: String,
    pub description: String,
    pub kind: &'static str,
    pub is_custom: bool,
    pub scope: Option<&'static str>,
    pub value_mode: &'static str,
    pub every_decision: Option<bool>,
    pub opp: Option<Pred>,
    pub act: Option<Pred>,
    pub formula: Option<String>,
    pub referenced_stat_ids: Vec<String>,
    pub custom_spec: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Returns the canonical AST/formula definition of any built-in, custom, or H2N3 popup stat.
pub async fn get_stat_definition(
    State(state): State<Arc<AppState>>,
    AxumPath(raw_stat_id): AxumPath<String>,
    Query(q): Query<StatDefQuery>,
) -> ApiResult<Json<StatDefResponse>> {
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<StatDefResponse> {
        let cached_popup = match q.popup_id {
            Some(pid) => Some(state.load_cached_popup(pid)?),
            None if looks_like_h2n_stat_id(&raw_stat_id) => {
                state.find_popup_for_stat(&raw_stat_id)?
            }
            None => None,
        };
        let fallback_registry;
        let registry: &StatRegistry = match cached_popup.as_deref() {
            Some(cp) => &cp.registry,
            None => {
                fallback_registry = state.build_registry_with_custom_stats();
                &fallback_registry
            }
        };

        let resolved_id = resolve_stat_id_in_registry(registry, &raw_stat_id)
            .ok_or_else(|| ApiError::not_found(format!("stat '{}' not found", raw_stat_id)))?;
        let def = registry
            .get(&resolved_id)
            .ok_or_else(|| ApiError::not_found(format!("stat '{}' not found", resolved_id)))?;

        let custom_rec = state
            .global_config
            .lock()
            .ok()
            .and_then(|cfg| cfg.get_custom_stat(&resolved_id).ok().flatten());
        let is_custom = custom_rec.is_some();
        let custom_spec = custom_rec
            .and_then(|rec| serde_json::from_str::<serde_json::Value>(&rec.spec_json).ok());
        let warnings = cached_popup
            .as_deref()
            .and_then(|cp| cp.compiled_h2n.as_ref())
            .and_then(|b| b.stat_warnings.get(&resolved_id))
            .cloned()
            .unwrap_or_default();

        Ok(match def {
            StatDef::Plain(p) => StatDefResponse {
                id: p.id.clone(),
                label: p.label.clone(),
                group: p.group.clone(),
                description: p.description.clone(),
                kind: "plain",
                is_custom,
                scope: Some(stat_scope_slug(p.scope)),
                value_mode: match p.value_mode {
                    StatValueMode::Frequency => "frequency",
                    StatValueMode::Mean { .. } => "mean",
                    StatValueMode::Count => "count",
                },
                every_decision: Some(p.every_decision),
                opp: Some(p.opp.clone()),
                act: Some(p.act.clone()),
                formula: None,
                referenced_stat_ids: Vec::new(),
                custom_spec,
                warnings,
            },
            StatDef::Expression(e) => StatDefResponse {
                id: e.id.clone(),
                label: e.label.clone(),
                group: e.group.clone(),
                description: e.description.clone(),
                kind: "expression",
                is_custom,
                scope: None,
                value_mode: "expression",
                every_decision: None,
                opp: None,
                act: None,
                formula: Some(e.formula.clone()),
                referenced_stat_ids: e.referenced_stat_ids().unwrap_or_default(),
                custom_spec,
                warnings,
            },
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// POST /api/stats/by-player — Evaluate any built-in/custom/H2N3 popup stats
// across ALL eligible players in one bounded-RAM parallel pass (or bounded
// multi-batch player-group passes when working accumulators exceed 512 MiB).
// ============================================================================

#[derive(Default, Deserialize)]
pub struct StatsByPlayerRequest {
    #[serde(default)]
    pub popup_id: Option<i64>,
    pub stat_ids: Vec<String>,
    #[serde(default)]
    pub min_hands: Option<u64>,
    #[serde(default)]
    pub player_ids: Option<Vec<u64>>,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
}

#[derive(Serialize)]
pub struct PlayerStatCellDto {
    pub value: Option<f64>,
    pub pct: Option<f64>,
    pub actions: u64,
    pub opps: u64,
    pub ev_from_node_bb_total: Option<f64>,
    pub net_bb_total: f64,
}

#[derive(Serialize)]
pub struct PlayerStatsRowDto {
    pub player_id: u64,
    pub room: String,
    pub name: String,
    pub hands: u64,
    pub stats: std::collections::BTreeMap<String, PlayerStatCellDto>,
}

#[derive(Serialize)]
pub struct StatsByPlayerResponse {
    pub eval_ms: f64,
    pub total_players: usize,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    pub offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ev_backfill_pending: bool,
    pub players: Vec<PlayerStatsRowDto>,
}

/// Custom Axum response wrapper serializing large `players` vectors in parallel
/// via `pd_stats::stats_pool()` while keeping small responses (< 512 rows) direct.
pub struct StatsByPlayerJson(pub StatsByPlayerResponse);

impl StatsByPlayerJson {
    pub fn to_json_bytes(&self) -> std::result::Result<Vec<u8>, serde_json::Error> {
        const PARALLEL_THRESHOLD: usize = 512;
        const CHUNK_ROWS: usize = 256;

        let resp = &self.0;
        if resp.players.len() < PARALLEL_THRESHOLD {
            return serde_json::to_vec(resp);
        }

        #[derive(Serialize)]
        struct StatsByPlayerHeader<'a> {
            eval_ms: f64,
            total_players: usize,
            truncated: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            limit: Option<usize>,
            offset: usize,
            #[serde(skip_serializing_if = "Option::is_none")]
            next_offset: Option<usize>,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            ev_backfill_pending: bool,
            players: &'a [PlayerStatsRowDto],
        }

        let header_stub = serde_json::to_vec(&StatsByPlayerHeader {
            eval_ms: resp.eval_ms,
            total_players: resp.total_players,
            truncated: resp.truncated,
            limit: resp.limit,
            offset: resp.offset,
            next_offset: resp.next_offset,
            ev_backfill_pending: resp.ev_backfill_pending,
            players: &[],
        })?;
        debug_assert!(header_stub.ends_with(b"[]}"));
        let prefix_len = header_stub.len().saturating_sub(2);

        use rayon::prelude::*;
        let chunks: Vec<std::result::Result<Vec<u8>, serde_json::Error>> =
            pd_stats::stats_pool().install(|| {
                resp.players
                    .par_chunks(CHUNK_ROWS)
                    .map(|slice| {
                        let mut out = Vec::with_capacity(slice.len() * 256);
                        for (i, row) in slice.iter().enumerate() {
                            if i > 0 {
                                out.push(b',');
                            }
                            serde_json::to_writer(&mut out, row)?;
                        }
                        Ok(out)
                    })
                    .collect()
            });

        let mut total_body_len = 0usize;
        let mut rendered = Vec::with_capacity(chunks.len());
        for c in chunks {
            let bytes = c?;
            total_body_len = total_body_len.saturating_add(bytes.len());
            rendered.push(bytes);
        }
        let comma_count = rendered.len().saturating_sub(1);
        let mut out = Vec::with_capacity(prefix_len + total_body_len + comma_count + 2);
        out.extend_from_slice(&header_stub[..prefix_len]);
        for (i, chunk_bytes) in rendered.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            out.extend_from_slice(chunk_bytes);
        }
        out.extend_from_slice(b"]}");
        Ok(out)
    }
}

impl IntoResponse for StatsByPlayerJson {
    fn into_response(self) -> Response {
        match self.to_json_bytes() {
            Ok(bytes) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                bytes,
            )
                .into_response(),
            Err(_) => Json(self.0).into_response(),
        }
    }
}

/// Use the same in-flight deltas as point reads. If a batch fails, preserve
/// the original best-effort behavior for every other player in the selection.
fn selected_summaries(db: &Database, ids: &[u64]) -> ApiResult<HashMap<u64, PlayerSummaryRecord>> {
    Ok(db.get_player_summaries_batch(ids)?)
}

fn player_label(
    db: &Database,
    pid: u64,
    loaded: Option<(pd_model::Room, String)>,
) -> (String, String) {
    loaded
        .or_else(|| db.player_name_owned(pid))
        .map(|(room, name)| (room.as_str().to_string(), name))
        .unwrap_or_else(|| ("unknown".to_string(), format!("Player #{pid}")))
}

fn try_stats_by_player_summary_fast_path(
    db: &Database,
    resolved_ids: &[(String, String)],
    query_filter: &pd_stats::QueryFilter,
    min_hands: u64,
    only_pids: Option<&std::collections::HashSet<u64>>,
    limit: usize,
    offset: usize,
) -> ApiResult<Option<(usize, Vec<PlayerStatsRowDto>)>> {
    if db.is_summary_dirty()
        || !query_filter.is_unfiltered_for_summary()
        || db.count_player_summaries()? == 0
    {
        return Ok(None);
    }
    let ev_backfill_pending = db.has_ev_overlay_backfill_pending();
    let all_supported = resolved_ids.iter().all(|(_, rid)| {
        rid.eq_ignore_ascii_case("HANDS")
            || rid.eq_ignore_ascii_case("BB_PER_100")
            || rid.eq_ignore_ascii_case("EV_BB_PER_100")
    });
    if !all_supported {
        return Ok(None);
    }
    db.warm_player_rooms_lookup()?;

    let build_row = |pid: u64, s: PlayerSummaryRecord, room: pd_model::Room, name: String| {
        let mut stats_out = std::collections::BTreeMap::new();
        for (raw_key, rid) in resolved_ids {
            let val = if rid.eq_ignore_ascii_case("HANDS") {
                Some(s.hands as f64)
            } else if rid.eq_ignore_ascii_case("BB_PER_100") {
                Some((s.net_bb_sum / (s.hands as f64)) * 100.0)
            } else if ev_backfill_pending {
                None
            } else {
                Some((s.ev_bb_sum / (s.hands as f64)) * 100.0)
            };
            stats_out.insert(
                raw_key.clone(),
                PlayerStatCellDto {
                    value: val,
                    pct: None,
                    actions: s.hands,
                    opps: s.hands,
                    ev_from_node_bb_total: (!ev_backfill_pending).then_some(s.ev_bb_sum),
                    net_bb_total: s.net_bb_sum,
                },
            );
        }
        PlayerStatsRowDto {
            player_id: pid,
            room: room.as_str().to_string(),
            name,
            hands: s.hands,
            stats: stats_out,
        }
    };

    db.check_no_orphan_player_summaries()?;

    if let Some(pids) = only_pids {
        let ids: Vec<_> = pids.iter().copied().collect();
        let mut rows = Vec::new();
        for batch in ids.chunks(2_000) {
            let mut summaries = db.get_player_summaries_batch(batch)?;
            summaries.retain(|_, s| s.hands > 0 && s.hands >= min_hands);
            let selected: Vec<_> = summaries.keys().copied().collect();
            let mut names = db.player_names_batch(&selected);
            for (pid, s) in summaries {
                let Some((room, name)) = names.remove(&pid).or_else(|| db.player_name_owned(pid))
                else {
                    return Err(ApiError::internal(format!(
                        "corrupt player_summary: player_id {pid} missing from meta.sqlite::players"
                    )));
                };
                if room == pd_model::Room::Unknown {
                    return Err(ApiError::internal(format!(
                        "corrupt player record: player_id {pid} has invalid room"
                    )));
                }
                rows.push(build_row(pid, s, room, name));
            }
        }
        rows.sort_unstable_by(|a, b| b.hands.cmp(&a.hands).then_with(|| a.player_id.cmp(&b.player_id)));
        let total = rows.len();
        let start = offset.min(total);
        let end = start.saturating_add(limit).min(total);
        return Ok(Some((total, rows.drain(start..end).collect())));
    }

    // The join already supplies the name and room, in hands DESC, player_id ASC
    // order. Do not throw them away and perform another SQLite read per player.
    let page = db.query_player_summaries(&pd_storage::PlayerSummaryQuery {
        room_id: None,
        name_contains: None,
        min_hands: Some(min_hands.max(1)),
        sort_by: "hands",
        limit,
        offset,
    })?;
    let total = page.total as usize;
    let mut rows = Vec::with_capacity(page.rows.len());
    for r in page.rows {
        if r.summary.hands == 0 || r.summary.hands < min_hands {
            continue;
        }
        let room = pd_model::Room::from_u8(r.room_id);
        if room == pd_model::Room::Unknown {
            return Err(ApiError::internal(format!(
                "corrupt player record: player_id {} has invalid room",
                r.player_id
            )));
        }
        rows.push(build_row(r.player_id, r.summary, room, r.name));
    }
    Ok(Some((total, rows)))
}

pub async fn stats_by_player(
    State(state): State<Arc<AppState>>,
    Json(req): Json<StatsByPlayerRequest>,
) -> ApiResult<StatsByPlayerJson> {
    if req.stat_ids.is_empty() {
        return Err(ApiError::bad_request("stat_ids cannot be empty"));
    }
    if req.stat_ids.len() > 200 {
        return Err(ApiError::bad_request("maximum 200 stats per by-player scan"));
    }
    let (_p, db_arc) = state.active_db()?;
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("stats-by-player scan cancelled by client"));
    }
    let state_cl = state.clone();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<StatsByPlayerResponse> {
        let _permit = permit;
        let is_aborted = || client_cancelled.load(Ordering::Relaxed);
        if is_aborted() {
            return Err(ApiError::cancelled("stats-by-player scan cancelled by client"));
        }
        let t0 = Instant::now();
        let (reg, resolved_ids): (StatRegistry, Vec<(String, String)>) =
            if let Some(pid) = req.popup_id {
                let cached = state_cl.load_cached_popup(pid)?;
                let mut pairs = Vec::with_capacity(req.stat_ids.len());
                for raw in &req.stat_ids {
                    let rid = resolve_stat_id_in_registry(&cached.registry, raw)
                        .ok_or_else(|| ApiError::bad_request(format!("unknown stat '{raw}' in popup {pid}")))?;
                    pairs.push((raw.clone(), rid));
                }
                (cached.registry.clone(), pairs)
            } else {
                let mut reg = state_cl.build_registry_with_custom_stats();
                let mut pairs = Vec::with_capacity(req.stat_ids.len());
                for raw in &req.stat_ids {
                    if let Some(rid) = resolve_stat_id_in_registry(&reg, raw) {
                        pairs.push((raw.clone(), rid));
                    } else if looks_like_h2n_stat_id(raw) {
                        if let Some(cached) = state_cl.find_popup_for_stat(raw)? {
                            reg.merge_from(&cached.registry);
                            let rid = resolve_stat_id_in_registry(&reg, raw).ok_or_else(|| {
                                ApiError::bad_request(format!("unknown stat '{raw}'"))
                            })?;
                            pairs.push((raw.clone(), rid));
                        } else {
                            return Err(ApiError::bad_request(format!("unknown stat '{raw}'")));
                        }
                    } else {
                        return Err(ApiError::bad_request(format!("unknown stat '{raw}'")));
                    }
                }
                (reg, pairs)
            };

        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let ev_backfill_pending = db.has_ev_overlay_backfill_pending();
        if is_aborted() {
            return Err(ApiError::cancelled("stats-by-player scan cancelled by client"));
        }
        let query_filter = build_query_filter(req.filter.as_ref())?;
        let min_hands = req.min_hands.unwrap_or(0);
        let eff_limit = req.limit.unwrap_or(5_000_000).clamp(1, 5_000_000);
        let eff_offset = req.offset.unwrap_or(0);
        let only_pids: Option<std::collections::HashSet<u64>> = req
            .player_ids
            .as_ref()
            .filter(|v| !v.is_empty())
            .map(|v| v.iter().copied().collect());

        if let Some((total_players, rows)) = try_stats_by_player_summary_fast_path(
            &db,
            &resolved_ids,
            &query_filter,
            min_hands,
            only_pids.as_ref(),
            eff_limit,
            eff_offset,
        )? {
            let truncated = eff_offset.saturating_add(rows.len()) < total_players;
            let next_offset = if truncated {
                Some(eff_offset.saturating_add(rows.len()))
            } else {
                None
            };
            return Ok(StatsByPlayerResponse {
                eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
                total_players,
                truncated,
                limit: Some(eff_limit),
                offset: eff_offset,
                next_offset,
                ev_backfill_pending,
                players: rows,
            });
        }

        let summary_dirty = db.is_summary_dirty() || db.count_player_summaries()? == 0;
        let dirty_unfiltered_hands = summary_dirty && query_filter.is_unfiltered_for_summary();
        let mut id_refs: Vec<&str> = resolved_ids.iter().map(|(_, rid)| rid.as_str()).collect();
        if dirty_unfiltered_hands && !id_refs.iter().any(|s| s.eq_ignore_ascii_case("HANDS")) {
            id_refs.push("HANDS");
        }
        let mut by_player = StatEngine::compute_per_player_cancellable(
            &db,
            &reg,
            &query_filter,
            &id_refs,
            min_hands,
            only_pids.as_ref(),
            &is_aborted,
        )?;

        let mut rows = Vec::with_capacity(by_player.len());
        let mut push_row = |pid, hands, label, smap: HashMap<String, pd_stats::StatResult>| {
            if hands < min_hands {
                return;
            }
            let (room, name) = player_label(&db, pid, label);
            let mut stats_out = std::collections::BTreeMap::new();
            for (raw_key, rid) in &resolved_ids {
                if let Some(r) = smap.get(rid) {
                    let hide_ev_val = ev_backfill_pending && reg.stat_depends_on_ev(rid);
                    stats_out.insert(
                        raw_key.clone(),
                        PlayerStatCellDto {
                            value: if hide_ev_val { None } else { r.value },
                            pct: if hide_ev_val { None } else { r.pct },
                            actions: r.actions,
                            opps: r.opps,
                            ev_from_node_bb_total: (!ev_backfill_pending)
                                .then_some(r.ev_from_node_bb_total),
                            net_bb_total: r.net_bb_total,
                        },
                    );
                }
            }
            rows.push(PlayerStatsRowDto {
                player_id: pid,
                room,
                name,
                hands,
                stats: stats_out,
            });
        };

        if dirty_unfiltered_hands {
            let ids: Vec<_> = by_player.keys().copied().collect();
            let mut names = db.player_names_batch(&ids);
            for (pid, smap) in by_player {
                let hands = smap.get("HANDS").map_or(0, |r| r.opps);
                push_row(pid, hands, names.remove(&pid), smap);
            }
        } else if summary_dirty {
            if by_player.len() <= 2_000 {
                let ids: Vec<_> = by_player.keys().copied().collect();
                let mut names = db.player_names_batch(&ids);
                for (pid, smap) in by_player {
                    let hands = db.try_player_hand_count(pid)?;
                    push_row(pid, hands, names.remove(&pid), smap);
                }
            } else {
                let quick = crate::handlers_players::aggregate_all_player_quick_stats_cancellable(
                    &db,
                    &client_cancelled,
                )?;
                let ids: Vec<_> = by_player.keys().copied().collect();
                let mut names = db.player_names_batch(&ids);
                for (pid, smap) in by_player {
                    let hands = quick.get(&pid).map_or(0, |s| s.hands);
                    push_row(pid, hands, names.remove(&pid), smap);
                }
            }
        } else if by_player.len() <= 2_000 {
            let ids: Vec<_> = by_player.keys().copied().collect();
            let summaries = selected_summaries(&db, &ids)?;
            let mut names = db.player_names_batch(&ids);
            for (pid, smap) in by_player {
                let hands = summaries.get(&pid).map_or(0, |s| s.hands);
                push_row(pid, hands, names.remove(&pid), smap);
            }
        } else {
            const PAGE: usize = 500_000;
            let mut sum_off = 0usize;
            loop {
                let sum_page = db.query_player_summaries(&pd_storage::PlayerSummaryQuery {
                    room_id: None,
                    name_contains: None,
                    min_hands: if min_hands > 0 { Some(min_hands) } else { None },
                    sort_by: "hands",
                    limit: PAGE,
                    offset: sum_off,
                })?;
                let got = sum_page.rows.len();
                for r in sum_page.rows {
                    if let Some(smap) = by_player.remove(&r.player_id) {
                        let label = (pd_model::Room::from_u8(r.room_id), r.name);
                        push_row(r.player_id, r.summary.hands, Some(label), smap);
                    }
                }
                sum_off += got;
                if got < PAGE || by_player.is_empty() {
                    break;
                }
            }
            // A legacy or incomplete summary can omit players found by the scan.
            for (pid, smap) in by_player {
                push_row(pid, 0, None, smap);
            }
        }
        rows.sort_unstable_by(|a, b| b.hands.cmp(&a.hands).then_with(|| a.player_id.cmp(&b.player_id)));
        let total_players = rows.len();
        let start = eff_offset.min(total_players);
        let end = start.saturating_add(eff_limit).min(total_players);
        let paged: Vec<PlayerStatsRowDto> = rows.drain(start..end).collect();
        let truncated = eff_offset.saturating_add(paged.len()) < total_players;
        let next_offset = if truncated {
            Some(eff_offset.saturating_add(paged.len()))
        } else {
            None
        };

        Ok(StatsByPlayerResponse {
            eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
            total_players,
            truncated,
            limit: Some(eff_limit),
            offset: eff_offset,
            next_offset,
            ev_backfill_pending,
            players: paged,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(StatsByPlayerJson(resp))
}

#[cfg(test)]
mod stats_by_player_json_tests {
    use super::*;

    #[test]
    fn parallel_stats_by_player_json_matches_serde_json_byte_for_byte() {
        for (limit, next_offset, ev_backfill_pending) in [
            (Some(640), Some(640), false),
            (None, None, true),
        ] {
            let mut players = Vec::with_capacity(640);
            for i in 0..640u64 {
                let mut stats = std::collections::BTreeMap::new();
                stats.insert(
                    "VPIP".to_string(),
                    PlayerStatCellDto {
                        value: Some(24.5 + (i as f64) * 0.01),
                        pct: Some(24.5 + (i as f64) * 0.01),
                        actions: 10 + i,
                        opps: 40 + i,
                        ev_from_node_bb_total: if ev_backfill_pending { None } else { Some(12.25) },
                        net_bb_total: -3.5 + (i as f64) * 0.1,
                    },
                );
                players.push(PlayerStatsRowDto {
                    player_id: i + 1,
                    room: "PokerStars".to_string(),
                    name: format!("Player_{i}_\"quoted\"\\n"),
                    hands: 1000 + i,
                    stats,
                });
            }
            let resp = StatsByPlayerResponse {
                eval_ms: 12.345,
                total_players: 2000,
                truncated: next_offset.is_some(),
                limit,
                offset: 0,
                next_offset,
                ev_backfill_pending,
                players,
            };
            let expected = serde_json::to_vec(&resp).unwrap();
            let got = StatsByPlayerJson(resp).to_json_bytes().unwrap();
            assert_eq!(got, expected);
        }
    }
}
