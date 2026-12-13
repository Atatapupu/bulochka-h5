use crate::dto::{
    build_query_filter, hand_set_str, parse_hand_set, parse_postflop_category,
    parse_sizing_basis, postflop_category_str, resolve_combo_mask, resolve_subject_global,
    sizing_basis_str, street_str, FilterSpec, StatSummaryDto, SubjectSpec,
};
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, CancelOnDrop};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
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
        // Expose ONLY the 17 minimal core built-in stats + user's saved custom stats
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
    pub ev_net_bb: f64,
    pub ev_from_node_bb: f64,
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

fn enrich_drilldown_entry(db: &Database, e: DrilldownEntry) -> DrilldownHandDto {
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
    // event reader (`with_hand_events` — ZERO permanent OnceLock RAM pinning at 500M scale!)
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
            timeline = seg.with_hand_events(h, |events| {
                build_hand_strip_timeline(h, events, e.seat_idx, bc_ref)
            });
        }
    }

    DrilldownHandDto {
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
        ev_net_bb: e.ev_net_bb,
        ev_from_node_bb: e.ev_from_node_bb,
        is_action: e.is_action,
        timeline,
    }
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
    pub ev_from_node_bb_sum: f64,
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
    pub ev_bb_sum: f64,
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
    pub ev_bb_sum: f64,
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
    pub ev_from_node_bb_sum: f64,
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

fn build_empty_matrix_dto() -> Matrix13x13Dto {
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
                ev_bb_sum: 0.0,
                ev_bb_mean: None,
                action_ev_bb_mean: None,
                miss_ev_bb_mean: None,
                net_bb_sum: 0.0,
            })
            .collect(),
    }
}

fn build_empty_categories_dto() -> PostflopCategoriesDto {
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
                ev_bb_sum: 0.0,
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

fn build_postflop_diagram_dto(diag: &PostflopDiagram19) -> PostflopDiagramDto {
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
            ev_from_node_bb_sum: c.ev_from_node_bb_sum,
            ev_from_node_bb_mean: if c.count > 0 {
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
            return Ok(InspectStatResponse {
                stat_scope: "hand",
                stat_skipped: false,
                stat: StatSummaryDto::from_result(stat_res, metric, decimals),
                extended: build_empty_extended_dto(),
                histograms: Vec::new(),
                matrix: build_empty_matrix_dto(),
                categories: build_empty_categories_dto(),
                postflop_diagram: build_postflop_diagram_dto(&PostflopDiagram19::empty()),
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
                },
                expression_formula: None,
                expression_components: Vec::new(),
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
            let items: Vec<DrilldownHandDto> = dd
                .hands
                .into_iter()
                .map(|e| enrich_drilldown_entry(&db, e))
                .collect();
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
                ev_net_bb_total: 0.0,
                ev_from_node_bb_total: 0.0,
                ev_from_node_bb_per_action: None,
                net_from_node_bb_total: 0.0,
                net_from_node_bb_per_action: None,
                bb_per_100: None,
                ev_bb_per_100: None,
                won_any_pot: 0,
                went_to_sd: 0,
                won_at_sd: 0,
            };
            let resp = InspectStatResponse {
                stat_scope: hands_only_scope,
                stat_skipped: true,
                stat: empty_stat,
                extended: build_empty_extended_dto(),
                histograms: Vec::new(),
                matrix: build_empty_matrix_dto(),
                categories: build_empty_categories_dto(),
                postflop_diagram: build_postflop_diagram_dto(&PostflopDiagram19::empty()),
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
                },
                expression_formula: None,
                expression_components: Vec::new(),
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
                let direct_refs = expr_def.referenced_stat_ids().unwrap_or_default();
                let mut eval_ids: Vec<String> = vec![resolved_stat_id.clone()];
                let mut seen: std::collections::HashSet<String> =
                    std::collections::HashSet::from([resolved_stat_id.to_ascii_lowercase()]);
                for r in &direct_refs {
                    if let Some(rid) = resolve_stat_id_in_registry(registry, r) {
                        if seen.insert(rid.to_ascii_lowercase()) && eval_ids.len() < 48 {
                            eval_ids.push(rid);
                        }
                    }
                }
                let refs: Vec<&str> = eval_ids.iter().map(String::as_str).collect();
                let res_map = StatEngine::compute_cancellable_with_cache(
                    &db, registry, &subject, &qf, &refs, &is_aborted, event_cache,
                )?;
                let main_res = res_map.get(&resolved_stat_id).cloned().unwrap_or_else(|| {
                    pd_stats::StatResult::from_expression(resolved_stat_id.clone(), None)
                });
                let stat_dto = StatSummaryDto::from_result(&main_res, metric, decimals);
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
                let resp = InspectStatResponse {
                    stat_scope: "expression",
                    stat_skipped: false,
                    stat: stat_dto,
                    extended: build_empty_extended_dto(),
                    histograms: Vec::new(),
                    matrix: build_empty_matrix_dto(),
                    categories: build_empty_categories_dto(),
                    postflop_diagram: build_postflop_diagram_dto(&PostflopDiagram19::empty()),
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
            weak_ev_bb_mean: if ext.weak_count > 0 {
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
                        ev_from_node_bb_mean: if b.count > 0 {
                            Some(b.ev_from_node_bb_sum / (b.count as f64))
                        } else {
                            None
                        },
                        ev_from_node_bb_sum: b.ev_from_node_bb_sum,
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
                    ev_bb_mean: if c.opps > 0 {
                        Some(c.ev_bb_sum / (c.opps as f64))
                    } else {
                        None
                    },
                    action_ev_bb_mean: if c.actions > 0 {
                        Some(c.action_ev_bb_sum / (c.actions as f64))
                    } else {
                        None
                    },
                    miss_ev_bb_mean: if misses > 0 {
                        Some((c.ev_bb_sum - c.action_ev_bb_sum) / (misses as f64))
                    } else {
                        None
                    },
                    ev_bb_sum: c.ev_bb_sum,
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
                ev_bb_mean: if cb.count > 0 {
                    Some(cb.ev_bb_sum / (cb.count as f64))
                } else {
                    None
                },
                action_ev_bb_mean: if cb.actions > 0 {
                    Some(cb.action_ev_bb_sum / (cb.actions as f64))
                } else {
                    None
                },
                miss_ev_bb_mean: if misses > 0 {
                    Some((cb.ev_bb_sum - cb.action_ev_bb_sum) / (misses as f64))
                } else {
                    None
                },
                ev_bb_sum: cb.ev_bb_sum,
                net_bb_sum: cb.net_bb_sum,
            });
        }

        let items: Vec<DrilldownHandDto> = dd
            .hands
            .into_iter()
            .map(|e| enrich_drilldown_entry(&db, e))
            .collect();

        let postflop_diagram_dto = build_postflop_diagram_dto(&dist.postflop_diagram);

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
            },
            expression_formula: None,
            expression_components: Vec::new(),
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
    pub action_hands: Vec<DrilldownHandDto>,
    pub miss_hands: Vec<DrilldownHandDto>,
    pub action_total: u64,
    pub miss_total: u64,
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
        let (stat_id, metric) = if is_expr_mode {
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
            reg.register_expression(expr_def);
            (id, "raw_number")
        } else {
            let pspec = req
                .plain
                .as_ref()
                .ok_or_else(|| ApiError::bad_request("plain payload required for mode='plain'"))?;
            let def = build_plain_stat_from_spec(pspec)?;
            let id = def.id.clone();
            reg.register_plain(def);
            (id, "frequency_pct")
        };

        let results =
            StatEngine::compute_cancellable(&db, &reg, &subject, &qf, &[stat_id.as_str()], &is_aborted)?;
        let res = results
            .get(&stat_id)
            .ok_or_else(|| ApiError::internal("stat preview produced no result"))?;
        let stat_dto = StatSummaryDto::from_result(res, metric, 2);

        let (action_hands, miss_hands, action_total, miss_total) = match query_stat_hands_with_minus_set_cancellable(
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
                    .map(|e| enrich_drilldown_entry(&db, e))
                    .collect();
                let miss_items = miss_dd
                    .hands
                    .into_iter()
                    .map(|e| enrich_drilldown_entry(&db, e))
                    .collect();
                let (act_tot, miss_tot) = if is_expr_mode {
                    (act_dd.total_count, miss_dd.total_count)
                } else {
                    (res.actions, res.opps.saturating_sub(res.actions))
                };
                (act_items, miss_items, act_tot, miss_tot)
            }
            Err(e @ pd_stats::StatsError::Cancelled) => return Err(e.into()),
            Err(_) => {
                let (act_tot, miss_tot) = if is_expr_mode {
                    (0, 0)
                } else {
                    (res.actions, res.opps.saturating_sub(res.actions))
                };
                (Vec::new(), Vec::new(), act_tot, miss_tot)
            }
        };

        Ok(PreviewStatResponse {
            eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
            stat: stat_dto,
            action_hands,
            miss_hands,
            action_total,
            miss_total,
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
// across ALL eligible players in one bounded-RAM parallel pass (~3–5s on 10M).
// ============================================================================

#[derive(Deserialize)]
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
}

#[derive(Serialize)]
pub struct PlayerStatCellDto {
    pub value: Option<f64>,
    pub pct: Option<f64>,
    pub actions: u64,
    pub opps: u64,
    pub ev_from_node_bb_total: f64,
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
    pub players: Vec<PlayerStatsRowDto>,
}

/// Fast HTTP JSON wrapper for [`StatsByPlayerResponse`].
///
/// Keeps `.0: StatsByPlayerResponse` source-compatible with direct handler callers while
/// serializing large payloads (e.g. 40k+ players / ~32 MB JSON) into a single pre-sized buffer
/// using parallel Rayon chunks — byte-for-byte identical to `serde_json::to_vec`.
pub struct StatsByPlayerJson(pub StatsByPlayerResponse);

fn stats_by_player_json_bytes(resp: &StatsByPlayerResponse) -> Result<Vec<u8>, serde_json::Error> {
    use rayon::prelude::*;
    use std::io::Write;

    let n_stats = resp.players.first().map_or(1, |r| r.stats.len().max(1));
    let est_row_bytes = 96 + n_stats * 144;

    if resp.players.len() <= 2_048 {
        let mut buf = Vec::with_capacity(64 + resp.players.len() * est_row_bytes);
        serde_json::to_writer(&mut buf, resp)?;
        return Ok(buf);
    }

    let mut header_buf = Vec::with_capacity(96);
    header_buf.extend_from_slice(b"{\"eval_ms\":");
    serde_json::to_writer(&mut header_buf, &resp.eval_ms)?;
    let _ = write!(
        &mut header_buf,
        ",\"total_players\":{},\"players\":[",
        resp.total_players
    );

    const CHUNK_ROWS: usize = 2_048;
    let chunks: Result<Vec<Vec<u8>>, serde_json::Error> = resp
        .players
        .par_chunks(CHUNK_ROWS)
        .map(|chunk| {
            let mut buf = Vec::with_capacity(chunk.len() * est_row_bytes);
            for (i, row) in chunk.iter().enumerate() {
                if i > 0 {
                    buf.push(b',');
                }
                serde_json::to_writer(&mut buf, row)?;
            }
            Ok(buf)
        })
        .collect();
    let chunks = chunks?;

    let payload_len: usize = chunks.iter().map(Vec::len).sum();
    let commas = chunks.len().saturating_sub(1);
    let mut out = Vec::with_capacity(header_buf.len() + payload_len + commas + 2);
    out.extend_from_slice(&header_buf);
    for (i, ch) in chunks.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(ch);
    }
    out.extend_from_slice(b"]}");
    Ok(out)
}

impl IntoResponse for StatsByPlayerJson {
    fn into_response(self) -> Response {
        match stats_by_player_json_bytes(&self.0) {
            Ok(bytes) => (
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                )],
                bytes,
            )
                .into_response(),
            Err(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                )],
                err.to_string(),
            )
                .into_response(),
        }
    }
}

/// Use the same in-flight deltas as point reads. If a batch fails, preserve
/// the original best-effort behavior for every other player in the selection.
fn selected_summaries(db: &Database, ids: &[u64]) -> HashMap<u64, PlayerSummaryRecord> {
    db.get_player_summaries_batch(ids).unwrap_or_else(|_| {
        ids.iter()
            .filter_map(|&pid| db.get_player_summary(pid).ok().flatten().map(|s| (pid, s)))
            .collect()
    })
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

#[derive(Clone, Copy)]
enum SummaryFastStatKind {
    Hands,
    NetBbMean { scale: f64 },
    EvNetBbMean { scale: f64 },
}

#[derive(Clone, Copy)]
enum HybridStatSource {
    Summary(SummaryFastStatKind),
    Compact(usize),
}

#[inline]
fn classify_summary_fast_stat(reg: &StatRegistry, rid: &str) -> Option<SummaryFastStatKind> {
    let StatDef::Plain(p) = reg.get(rid)? else {
        return None;
    };
    if p.filter.is_some() || p.scope != StatScope::Hand || p.opp != Pred::True {
        return None;
    }
    match p.value_mode {
        StatValueMode::Count if p.act == Pred::True => Some(SummaryFastStatKind::Hands),
        StatValueMode::Mean {
            field: pd_stats::NumericField::NetBb,
            scale,
        } => Some(SummaryFastStatKind::NetBbMean { scale }),
        StatValueMode::Mean {
            field: pd_stats::NumericField::EvNetBb,
            scale,
        } => Some(SummaryFastStatKind::EvNetBbMean { scale }),
        _ => None,
    }
}

#[inline]
fn build_summary_cell(s: &PlayerSummaryRecord, kind: SummaryFastStatKind) -> PlayerStatCellDto {
    let val = match kind {
        SummaryFastStatKind::Hands => Some(s.hands as f64),
        SummaryFastStatKind::NetBbMean { scale } => Some((s.net_bb_sum / (s.hands as f64)) * scale),
        SummaryFastStatKind::EvNetBbMean { scale } => {
            Some((s.ev_bb_sum / (s.hands as f64)) * scale)
        }
    };
    PlayerStatCellDto {
        value: val,
        pct: None,
        actions: s.hands,
        opps: s.hands,
        ev_from_node_bb_total: s.ev_bb_sum,
        net_bb_total: s.net_bb_sum,
    }
}

#[inline]
fn build_compact_cell(c: &pd_stats::CompactStatCell) -> PlayerStatCellDto {
    PlayerStatCellDto {
        value: c.value,
        pct: c.pct,
        actions: c.actions,
        opps: c.opps,
        ev_from_node_bb_total: c.ev_from_node_bb_total,
        net_bb_total: c.net_bb_total,
    }
}

/// Exact `player_summary` fast-path for unfiltered `/api/stats/by-player` requests.
///
/// **Strict Zero-Accuracy-Loss Proof:**
/// - **Supported (100% bit-exact across all 6 `PlayerStatCellDto` fields):**
///   Unfiltered `StatScope::Hand` stats with `opp == Pred::True` and no per-stat filter:
///   `HANDS` (`Count`, `act == Pred::True`), `BB_PER_100` (`Mean { NetBb, scale }`), and
///   `EV_BB_PER_100` (`Mean { EvNetBb, scale }`). Both VM and `player_summary` include walks,
///   `DEAD_SB_HAND`, and 0-bb hands (`bb_units.max(1)`), ignore card overlays (unfiltered),
///   and reflect tombstoned uploads whenever `!db.is_summary_dirty()`. Validating `StatDef::Plain`
///   against `reg` also prevents a custom/popup stat with a per-stat filter from shadowing a
///   canonical ID and hitting this fast-path.
/// - **Intentionally EXCLUDED (`VPIP`, `PFR`, `THREEBET`, `WTSD`, `WWSF`, `WSD`):**
///   1. `PlayerStatCellDto` unconditionally serializes `net_bb_total` and `ev_from_node_bb_total`
///      summed ONLY over matched action hands (e.g. hands where Hero VPIP'd/PFR'd), whereas
///      `player_summary` only stores all-hands `net_bb_sum` / `ev_bb_sum`.
///   2. `scan_hand_summary_masks` sets `pfr_mask` on every preflop `ActionKind::AllIn` (even
///      all-in calls) and skips `seat >= 16`, whereas the VM resolves call-vs-raise exactly.
///   3. `THREEBET` in the VM is Decision-scope (`NBets == 1 && NShortAllins == 0 && RaiseAvail`
///      under `AllInMode`), not `pf_flags::THREE_BET_OPP`; `WTSD`/`WWSF`/`WSD` use `Pred::ActedFlop`
///      and `WON_ANY_POT`, whereas `player_summary` uses `saw_flop_count` and `WWSF_WON`.
///   These stats must evaluate through `StatEngine::compute_per_player[_compact]_cancellable`
///   (and mixed requests combining summary-exact + compact stats use
///   `try_stats_by_player_hybrid_fast_path`).
fn try_stats_by_player_summary_fast_path(
    db: &Database,
    reg: &StatRegistry,
    resolved_ids: &[(String, String)],
    query_filter: &pd_stats::QueryFilter,
    min_hands: u64,
    only_pids: Option<&std::collections::HashSet<u64>>,
) -> Option<Vec<PlayerStatsRowDto>> {
    use rayon::prelude::*;

    if db.is_summary_dirty()
        || !query_filter.is_unfiltered_for_summary()
        || db.count_player_summaries().unwrap_or(0) == 0
    {
        return None;
    }

    let mut stat_kinds = Vec::with_capacity(resolved_ids.len());
    for (raw_key, rid) in resolved_ids {
        let kind = classify_summary_fast_stat(reg, rid)?;
        stat_kinds.push((raw_key.as_str(), kind));
    }

    let build_row_from_parts = |pid: u64, s: PlayerSummaryRecord, room: String, name: String| {
        let mut stats_out = std::collections::BTreeMap::new();
        for &(raw_key, kind) in &stat_kinds {
            stats_out.insert(raw_key.to_string(), build_summary_cell(&s, kind));
        }
        PlayerStatsRowDto {
            player_id: pid,
            room,
            name,
            hands: s.hands,
            stats: stats_out,
        }
    };

    if let Some(pids) = only_pids {
        let ids: Vec<_> = pids.iter().copied().collect();
        let mut rows = Vec::new();
        for batch in ids.chunks(2_000) {
            let mut summaries = selected_summaries(db, batch);
            summaries.retain(|_, s| s.hands > 0 && s.hands >= min_hands);
            let selected: Vec<_> = summaries.keys().copied().collect();
            let mut names = db.player_names_batch(&selected);
            for (pid, s) in summaries {
                let (room, name) = player_label(db, pid, names.remove(&pid));
                rows.push(build_row_from_parts(pid, s, room, name));
            }
        }
        rows.sort_unstable_by(|a, b| b.hands.cmp(&a.hands).then_with(|| a.player_id.cmp(&b.player_id)));
        return Some(rows);
    }

    // The join already supplies the name and room, in hands DESC, player_id ASC
    // order. Do not throw them away and perform another SQLite read per player.
    let page = db
        .query_player_summaries(&pd_storage::PlayerSummaryQuery {
            room_id: None,
            name_contains: None,
            min_hands: Some(min_hands.max(1)),
            sort_by: "hands",
            limit: 5_000_000,
            offset: 0,
        })
        .ok()?;
    let rows = if page.rows.len() > 2_048 {
        page.rows
            .into_par_iter()
            .filter(|r| r.summary.hands > 0 && r.summary.hands >= min_hands)
            .map(|r| {
                let room = pd_model::Room::from_u8(r.room_id).as_str().to_string();
                build_row_from_parts(r.player_id, r.summary, room, r.name)
            })
            .collect()
    } else {
        page.rows
            .into_iter()
            .filter(|r| r.summary.hands > 0 && r.summary.hands >= min_hands)
            .map(|r| {
                let room = pd_model::Room::from_u8(r.room_id).as_str().to_string();
                build_row_from_parts(r.player_id, r.summary, room, r.name)
            })
            .collect()
    };
    Some(rows)
}

/// Zero-loss hybrid fast-path for unfiltered `/api/stats/by-player` requests that combine
/// summary-exact stats (`HANDS`, `BB_PER_100`, `EV_BB_PER_100`) with `CompactFreqAcc`-compatible
/// frequency/count stats (`VPIP`, `PFR`, `THREEBET`, `CBET_FLOP`, etc.).
///
/// Runs `player_summary` SQLite query and Lean-sidecar `compute_per_player_compact_cancellable`
/// concurrently via `std::thread::scope`, then merges per player in exact `(hands DESC, player_id ASC)`
/// order without ever falling back to heavy 152B `StatAccumulator`.
fn try_stats_by_player_hybrid_fast_path<F>(
    db: &Database,
    reg: &StatRegistry,
    resolved_ids: &[(String, String)],
    query_filter: &pd_stats::QueryFilter,
    min_hands: u64,
    only_pids: Option<&std::collections::HashSet<u64>>,
    is_aborted: &F,
) -> ApiResult<Option<Vec<PlayerStatsRowDto>>>
where
    F: Fn() -> bool + Sync,
{
    use rayon::prelude::*;

    if db.is_summary_dirty()
        || !query_filter.is_unfiltered_for_summary()
        || db.count_player_summaries().unwrap_or(0) == 0
    {
        return Ok(None);
    }

    let mut plan: Vec<(&str, HybridStatSource)> = Vec::with_capacity(resolved_ids.len());
    let mut compact_id_refs: Vec<&str> = Vec::new();
    let mut has_summary = false;

    for (raw_key, rid) in resolved_ids {
        if let Some(kind) = classify_summary_fast_stat(reg, rid) {
            has_summary = true;
            plan.push((raw_key.as_str(), HybridStatSource::Summary(kind)));
        } else {
            let Some(StatDef::Plain(p)) = reg.get(rid) else {
                return Ok(None);
            };
            if !matches!(
                p.value_mode,
                StatValueMode::Frequency | StatValueMode::Count
            ) {
                return Ok(None);
            }
            let c_idx = compact_id_refs.len();
            compact_id_refs.push(rid.as_str());
            plan.push((raw_key.as_str(), HybridStatSource::Compact(c_idx)));
        }
    }

    // Pure summary or pure compact requests are handled by their dedicated paths.
    if !has_summary || compact_id_refs.is_empty() {
        return Ok(None);
    }

    if is_aborted() {
        return Err(ApiError::cancelled("stats-by-player scan cancelled by client"));
    }

    const ZERO_COMPACT_CELL: pd_stats::CompactStatCell = pd_stats::CompactStatCell {
        value: None,
        pct: None,
        actions: 0,
        opps: 0,
        ev_from_node_bb_total: 0.0,
        net_bb_total: 0.0,
    };
    let n_compact = compact_id_refs.len();

    let build_merged_row = |pid: u64,
                            s: &PlayerSummaryRecord,
                            room: String,
                            name: String,
                            compact_slice: &[pd_stats::CompactStatCell]| {
        let mut stats_out = std::collections::BTreeMap::new();
        for &(raw_key, src) in &plan {
            let cell = match src {
                HybridStatSource::Summary(kind) => build_summary_cell(s, kind),
                HybridStatSource::Compact(c_idx) => build_compact_cell(&compact_slice[c_idx]),
            };
            stats_out.insert(raw_key.to_string(), cell);
        }
        PlayerStatsRowDto {
            player_id: pid,
            room,
            name,
            hands: s.hands,
            stats: stats_out,
        }
    };

    if let Some(pids) = only_pids {
        let (summary_rows, compact_opt): (
            Vec<(u64, PlayerSummaryRecord, String, String)>,
            Option<pd_stats::CompactPerPlayerResult>,
        ) = std::thread::scope(|scope| -> ApiResult<_> {
            let sum_handle = scope.spawn(|| {
                let ids: Vec<_> = pids.iter().copied().collect();
                let mut out = Vec::with_capacity(ids.len());
                for batch in ids.chunks(2_000) {
                    let mut summaries = selected_summaries(db, batch);
                    summaries.retain(|_, s| s.hands > 0 && s.hands >= min_hands);
                    let selected: Vec<_> = summaries.keys().copied().collect();
                    let mut names = db.player_names_batch(&selected);
                    for (pid, s) in summaries {
                        let (room, name) = player_label(db, pid, names.remove(&pid));
                        out.push((pid, s, room, name));
                    }
                }
                out.sort_unstable_by(|a, b| b.1.hands.cmp(&a.1.hands).then_with(|| a.0.cmp(&b.0)));
                out
            });
            let compact_res = StatEngine::compute_per_player_compact_cancellable(
                db,
                reg,
                query_filter,
                &compact_id_refs,
                min_hands,
                Some(pids),
                is_aborted,
            );
            let sum_rows = sum_handle
                .join()
                .map_err(|_| ApiError::internal("hybrid summary worker panicked"))?;
            Ok((sum_rows, compact_res?))
        })?;

        let Some(mut compact) = compact_opt else {
            return Ok(None);
        };
        if is_aborted() {
            return Err(ApiError::cancelled("stats-by-player scan cancelled by client"));
        }

        let mut cells_buf = Vec::with_capacity(n_compact);
        let mut rows = Vec::with_capacity(summary_rows.len());
        let zero_slice = vec![ZERO_COMPACT_CELL; n_compact];
        for (pid, s, room, name) in summary_rows {
            let c_slice: &[pd_stats::CompactStatCell] =
                if compact.take_player_cells(pid, &mut cells_buf) {
                    &cells_buf
                } else {
                    &zero_slice
                };
            rows.push(build_merged_row(pid, &s, room, name, c_slice));
        }
        let mut had_extra = false;
        compact.for_each_remaining(|_, _| had_extra = true);
        if had_extra {
            return Ok(None);
        }
        return Ok(Some(rows));
    }

    // Full-DB unfiltered hybrid query: overlap SQLite `query_player_summaries` with Lean
    // `compute_per_player_compact_cancellable` across threads so wall-clock is max(SQLite, VM).
    const SUMMARY_LIMIT: usize = 5_000_000;
    let (sum_page_res, compact_opt) = std::thread::scope(|scope| -> ApiResult<_> {
        let sum_handle = scope.spawn(|| {
            db.query_player_summaries(&pd_storage::PlayerSummaryQuery {
                room_id: None,
                name_contains: None,
                min_hands: Some(min_hands.max(1)),
                sort_by: "hands",
                limit: SUMMARY_LIMIT,
                offset: 0,
            })
        });
        let compact_res = StatEngine::compute_per_player_compact_cancellable(
            db,
            reg,
            query_filter,
            &compact_id_refs,
            min_hands,
            None,
            is_aborted,
        );
        let sum_res = sum_handle
            .join()
            .map_err(|_| ApiError::internal("hybrid summary worker panicked"))?;
        Ok((sum_res, compact_res?))
    })?;

    let Ok(sum_page) = sum_page_res else {
        return Ok(None);
    };
    let Some(mut compact) = compact_opt else {
        return Ok(None);
    };
    if is_aborted() {
        return Err(ApiError::cancelled("stats-by-player scan cancelled by client"));
    }
    if sum_page.rows.len() >= SUMMARY_LIMIT {
        return Ok(None);
    }

    // Drain compact cells into one contiguous arena (1 allocation) in exact summary order.
    let valid_rows: Vec<_> = sum_page
        .rows
        .into_iter()
        .filter(|r| r.summary.hands > 0 && r.summary.hands >= min_hands)
        .collect();
    let mut flat_compact: Vec<pd_stats::CompactStatCell> =
        Vec::with_capacity(valid_rows.len() * n_compact);
    let mut cells_buf: Vec<pd_stats::CompactStatCell> = Vec::with_capacity(n_compact);
    for r in &valid_rows {
        if compact.take_player_cells(r.player_id, &mut cells_buf) {
            flat_compact.extend_from_slice(&cells_buf);
        } else {
            flat_compact.extend(std::iter::repeat(ZERO_COMPACT_CELL).take(n_compact));
        }
    }

    // Safety guard: if any player in the segment scan was missing from `player_summary`,
    // fall back to full `compute_per_player_cancellable` for 100% parity.
    let mut had_extra = false;
    compact.for_each_remaining(|_, _| had_extra = true);
    if had_extra {
        return Ok(None);
    }

    let rows = if valid_rows.len() > 2_048 {
        valid_rows
            .into_par_iter()
            .enumerate()
            .map(|(idx, r)| {
                let room = pd_model::Room::from_u8(r.room_id).as_str().to_string();
                let off = idx * n_compact;
                build_merged_row(
                    r.player_id,
                    &r.summary,
                    room,
                    r.name,
                    &flat_compact[off..off + n_compact],
                )
            })
            .collect()
    } else {
        valid_rows
            .into_iter()
            .enumerate()
            .map(|(idx, r)| {
                let room = pd_model::Room::from_u8(r.room_id).as_str().to_string();
                let off = idx * n_compact;
                build_merged_row(
                    r.player_id,
                    &r.summary,
                    room,
                    r.name,
                    &flat_compact[off..off + n_compact],
                )
            })
            .collect()
    };

    Ok(Some(rows))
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
        if is_aborted() {
            return Err(ApiError::cancelled("stats-by-player scan cancelled by client"));
        }
        let query_filter = build_query_filter(req.filter.as_ref())?;
        let min_hands = req.min_hands.unwrap_or(0);
        let only_pids: Option<std::collections::HashSet<u64>> = req
            .player_ids
            .as_ref()
            .filter(|v| !v.is_empty())
            .map(|v| v.iter().copied().collect());

        if let Some(rows) = try_stats_by_player_summary_fast_path(
            &db,
            &reg,
            &resolved_ids,
            &query_filter,
            min_hands,
            only_pids.as_ref(),
        ) {
            let total_players = rows.len();
            return Ok(StatsByPlayerResponse {
                eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
                total_players,
                players: rows,
            });
        }

        if let Some(rows) = try_stats_by_player_hybrid_fast_path(
            &db,
            &reg,
            &resolved_ids,
            &query_filter,
            min_hands,
            only_pids.as_ref(),
            &is_aborted,
        )? {
            let total_players = rows.len();
            return Ok(StatsByPlayerResponse {
                eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
                total_players,
                players: rows,
            });
        }

        let id_refs: Vec<&str> = resolved_ids.iter().map(|(_, rid)| rid.as_str()).collect();
        let mut rows: Vec<PlayerStatsRowDto>;
        let mut needs_sort = true;

        if let Some(mut compact) = StatEngine::compute_per_player_compact_cancellable(
            &db,
            &reg,
            &query_filter,
            &id_refs,
            min_hands,
            only_pids.as_ref(),
            &is_aborted,
        )? {
            rows = Vec::with_capacity(compact.len());
            let mut cells_buf: Vec<pd_stats::CompactStatCell> =
                Vec::with_capacity(resolved_ids.len());
            let mut push_compact_row = |pid, hands, label, cells: &[pd_stats::CompactStatCell]| {
                let (room, name) = player_label(&db, pid, label);
                let mut stats_out = std::collections::BTreeMap::new();
                for ((raw_key, _), c) in resolved_ids.iter().zip(cells.iter()) {
                    stats_out.insert(
                        raw_key.clone(),
                        PlayerStatCellDto {
                            value: c.value,
                            pct: c.pct,
                            actions: c.actions,
                            opps: c.opps,
                            ev_from_node_bb_total: c.ev_from_node_bb_total,
                            net_bb_total: c.net_bb_total,
                        },
                    );
                }
                rows.push(PlayerStatsRowDto {
                    player_id: pid,
                    room,
                    name,
                    hands,
                    stats: stats_out,
                });
            };

            if compact.len() <= 2_000 {
                let ids = compact.player_ids();
                let summaries = selected_summaries(&db, &ids);
                let mut names = db.player_names_batch(&ids);
                for pid in ids {
                    if compact.take_player_cells(pid, &mut cells_buf) {
                        let hands = summaries.get(&pid).map_or(0, |s| s.hands);
                        push_compact_row(pid, hands, names.remove(&pid), &cells_buf);
                    }
                }
            } else {
                let sum_page = db.query_player_summaries(&pd_storage::PlayerSummaryQuery {
                    room_id: None,
                    name_contains: None,
                    min_hands: if min_hands > 0 { Some(min_hands) } else { None },
                    sort_by: "hands",
                    limit: 5_000_000,
                    offset: 0,
                })?;
                for r in sum_page.rows {
                    if compact.take_player_cells(r.player_id, &mut cells_buf) {
                        let label = (pd_model::Room::from_u8(r.room_id), r.name);
                        push_compact_row(r.player_id, r.summary.hands, Some(label), &cells_buf);
                    }
                }
                let mut had_extra = false;
                compact.for_each_remaining(|pid, cells| {
                    had_extra = true;
                    push_compact_row(pid, 0, None, cells);
                });
                needs_sort = had_extra;
            }
        } else {
            let mut by_player = StatEngine::compute_per_player_cancellable(
                &db,
                &reg,
                &query_filter,
                &id_refs,
                min_hands,
                only_pids.as_ref(),
                &is_aborted,
            )?;

            rows = Vec::with_capacity(by_player.len());
            let mut push_row = |pid, hands, label, smap: HashMap<String, pd_stats::StatResult>| {
                let (room, name) = player_label(&db, pid, label);
                let mut stats_out = std::collections::BTreeMap::new();
                for (raw_key, rid) in &resolved_ids {
                    if let Some(r) = smap.get(rid) {
                        stats_out.insert(
                            raw_key.clone(),
                            PlayerStatCellDto {
                                value: r.value,
                                pct: r.pct,
                                actions: r.actions,
                                opps: r.opps,
                                ev_from_node_bb_total: r.ev_from_node_bb_total,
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

            if by_player.len() <= 2_000 {
                let ids: Vec<_> = by_player.keys().copied().collect();
                let summaries = selected_summaries(&db, &ids);
                let mut names = db.player_names_batch(&ids);
                for (pid, smap) in by_player {
                    let hands = summaries.get(&pid).map_or(0, |s| s.hands);
                    push_row(pid, hands, names.remove(&pid), smap);
                }
            } else {
                let sum_page = db.query_player_summaries(&pd_storage::PlayerSummaryQuery {
                    room_id: None,
                    name_contains: None,
                    min_hands: if min_hands > 0 { Some(min_hands) } else { None },
                    sort_by: "hands",
                    limit: 5_000_000,
                    offset: 0,
                })?;
                // Consume the joined rows directly in `hands DESC, player_id ASC` order instead of
                // building a second map and fetching all names again.
                for r in sum_page.rows {
                    if let Some(smap) = by_player.remove(&r.player_id) {
                        let label = (pd_model::Room::from_u8(r.room_id), r.name);
                        push_row(r.player_id, r.summary.hands, Some(label), smap);
                    }
                }
                // If every player was matched in `sum_page.rows`, `rows` is already strictly sorted
                // by `(hands DESC, player_id ASC)` from SQLite's `ORDER BY ps.hands DESC, ps.player_id ASC`.
                needs_sort = !by_player.is_empty();
                // A legacy or incomplete summary can omit players found by the scan.
                for (pid, smap) in by_player {
                    push_row(pid, 0, None, smap);
                }
            }
        }
        if needs_sort {
            rows.sort_unstable_by(|a, b| b.hands.cmp(&a.hands).then_with(|| a.player_id.cmp(&b.player_id)));
        }
        let total_players = rows.len();

        Ok(StatsByPlayerResponse {
            eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
            total_players,
            players: rows,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(StatsByPlayerJson(resp))
}

#[cfg(test)]
mod ws5_stats_fast_path_tests {
    use super::*;

    fn make_ps_hands_with_walk_and_vpip() -> Vec<String> {
        vec![
            "\
PokerStars Hand #910001:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 UTC
Table 'WalkTest' 6-max Seat #1 is the button
Seat 1: Alpha ($100.00 in chips)
Seat 2: Beta ($100.00 in chips)
Seat 3: Gamma ($100.00 in chips)
Beta: posts small blind $0.50
Gamma: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [Ah Kd]
Alpha: raises $2.00 to $3.00
Beta: folds
Gamma: calls $2.00
*** FLOP *** [As 7d 2c]
Gamma: checks
Alpha: bets $4.00
Gamma: folds
Uncalled bet ($4.00) returned to Alpha
Alpha collected $6.25 from pot
*** SUMMARY ***
Total pot $6.50 | Rake $0.25
Board [As 7d 2c]"
                .to_string(),
            "\
PokerStars Hand #910002:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:01:00 UTC
Table 'WalkTest' 6-max Seat #2 is the button
Seat 1: Alpha ($103.25 in chips)
Seat 2: Beta ($99.50 in chips)
Seat 3: Gamma ($97.00 in chips)
Gamma: posts small blind $0.50
Alpha: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [7c 2d]
Beta: folds
Gamma: folds
Uncalled bet ($0.50) returned to Alpha
Alpha collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0.00"
                .to_string(),
            "\
PokerStars Hand #910003:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:02:00 UTC
Table 'WalkTest' 6-max Seat #3 is the button
Seat 1: Alpha ($103.75 in chips)
Seat 2: Beta ($99.50 in chips)
Seat 3: Gamma ($96.50 in chips)
Alpha: posts small blind $0.50
Beta: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [9s 9h]
Gamma: folds
Alpha: folds
Uncalled bet ($0.50) returned to Beta
Beta collected $1.00 from pot
*** SUMMARY ***
Total pot $1.00 | Rake $0.00"
                .to_string(),
        ]
    }

    #[test]
    fn ws5_summary_fast_path_bit_exact_with_vm_and_strictly_guards_conditional_stats() {
        let dir = std::env::temp_dir().join(format!(
            "pd_ws5_stats_fp_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let (canonical, quarantine) =
            crate::importer::process_hand_chunk(make_ps_hands_with_walk_and_vpip(), true, 1);
        assert_eq!(canonical.len(), 3);
        db.ingest_hands("walk_test.txt", canonical, quarantine)
            .unwrap();

        let reg = pd_stats::canonical_pack();
        let qf = pd_stats::QueryFilter::default();

        // 1. Supported unfiltered Hand-scope Pred::True stats match VM compute_per_player bit-for-bit
        //    (including on walk hand #910002!).
        let supported = vec![
            ("HANDS".to_string(), "HANDS".to_string()),
            ("BB_PER_100".to_string(), "BB_PER_100".to_string()),
            ("EV_BB_PER_100".to_string(), "EV_BB_PER_100".to_string()),
        ];
        let fp_rows = try_stats_by_player_summary_fast_path(&db, &reg, &supported, &qf, 1, None)
            .expect("HANDS/BB_PER_100/EV_BB_PER_100 must hit summary fast-path");
        let vm_map = StatEngine::compute_per_player_cancellable(
            &db,
            &reg,
            &qf,
            &["HANDS", "BB_PER_100", "EV_BB_PER_100"],
            1,
            None,
            &|| false,
        )
        .unwrap();
        assert_eq!(fp_rows.len(), vm_map.len());
        assert_eq!(fp_rows.len(), 3);
        for row in &fp_rows {
            let vm_row = vm_map.get(&row.player_id).expect("player present in VM");
            for key in ["HANDS", "BB_PER_100", "EV_BB_PER_100"] {
                let fc = &row.stats[key];
                let vc = &vm_row[key];
                assert_eq!(fc.actions, vc.actions, "actions mismatch for {key}");
                assert_eq!(fc.opps, vc.opps, "opps mismatch for {key}");
                assert_eq!(fc.pct, vc.pct, "pct mismatch for {key}");
                assert!(
                    (fc.value.unwrap() - vc.value.unwrap()).abs() < 1e-12,
                    "value mismatch for {key}"
                );
                assert!(
                    (fc.net_bb_total - vc.net_bb_total).abs() < 1e-12,
                    "net_bb_total mismatch for {key}"
                );
                assert!(
                    (fc.ev_from_node_bb_total - vc.ev_from_node_bb_total).abs() < 1e-12,
                    "ev_from_node_bb_total mismatch for {key}"
                );
            }
        }

        // Also test `only_pids` subset fast-path parity.
        let subset: std::collections::HashSet<u64> =
            fp_rows.iter().take(2).map(|r| r.player_id).collect();
        let fp_sub =
            try_stats_by_player_summary_fast_path(&db, &reg, &supported, &qf, 1, Some(&subset))
                .expect("subset must hit fast-path");
        assert_eq!(fp_sub.len(), 2);

        // 2. VPIP / PFR / THREEBET / WTSD / WWSF / WSD MUST bypass summary fast-path because
        //    VM `net_bb_total` / `ev_from_node_bb_total` sum ONLY over matched action hands!
        for forbidden in ["VPIP", "PFR", "THREEBET", "WTSD", "WWSF", "WSD"] {
            let req_ids = vec![
                ("HANDS".to_string(), "HANDS".to_string()),
                (forbidden.to_string(), forbidden.to_string()),
            ];
            assert!(
                try_stats_by_player_summary_fast_path(&db, &reg, &req_ids, &qf, 1, None).is_none(),
                "{forbidden} MUST NOT use player_summary fast-path"
            );
        }

        // Prove mathematically on Alpha: Alpha VPIP'd in hand 1 (+3.25bb), walked in hand 2 (+0.50bb),
        // folded SB in hand 3 (-0.50bb). Total net_bb = +3.25bb, while VPIP net_bb_total = +3.25bb;
        // for Gamma: VPIP'd in hand 1 (-3.00bb), folded SB in hand 2 (-0.50bb), folded BTN in hand 3 (0).
        // Total net_bb = -3.50bb != VPIP net_bb_total = -3.00bb!
        let vpip_vm = StatEngine::compute_per_player_cancellable(
            &db,
            &reg,
            &qf,
            &["HANDS", "VPIP"],
            1,
            None,
            &|| false,
        )
        .unwrap();
        let gamma_id = fp_rows
            .iter()
            .find(|r| r.name == "Gamma")
            .unwrap()
            .player_id;
        let gamma_hands_net = vpip_vm[&gamma_id]["HANDS"].net_bb_total;
        let gamma_vpip_net = vpip_vm[&gamma_id]["VPIP"].net_bb_total;
        assert!(
            (gamma_hands_net - gamma_vpip_net).abs() > 0.25,
            "VPIP conditional net_bb_total ({gamma_vpip_net}) differs from all-hands net_bb_sum ({gamma_hands_net})"
        );

        // 3. A custom/popup stat shadowing "HANDS" with a per-stat filter MUST bypass fast-path.
        let mut custom_reg = pd_stats::canonical_pack();
        let mut filtered_hands = pd_stats::PlainStatDef::count(
            "HANDS",
            StatScope::Hand,
            Pred::True,
            "Filtered hands shadow",
        );
        let mut fqf = pd_stats::QueryFilter::default();
        fqf.exclude_walks = true;
        filtered_hands.filter = Some(fqf);
        custom_reg.register_plain(filtered_hands);
        assert!(
            try_stats_by_player_summary_fast_path(
                &db,
                &custom_reg,
                &[("HANDS".to_string(), "HANDS".to_string())],
                &qf,
                1,
                None,
            )
            .is_none(),
            "filtered HANDS shadow must bypass unfiltered summary fast-path"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws5_stats_by_player_hybrid_fast_path_exact_parity_and_parallel_json_byte_identical() {
        let dir = std::env::temp_dir().join(format!(
            "pd_ws5_stats_hybrid_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let (chunk, quality) =
            crate::importer::process_hand_chunk(make_ps_hands_with_walk_and_vpip(), true, 1);
        db.ingest_hands("hybrid_test.txt", chunk, quality).unwrap();

        let reg = pd_stats::canonical_pack();
        let qf = pd_stats::QueryFilter::default();

        // Exact HTTP_13 stat set + CBET_FLOP (exercises zero-opp player who never saw a flop!).
        let mixed: Vec<(String, String)> = [
            "HANDS",
            "VPIP",
            "PFR",
            "BB_PER_100",
            "EV_BB_PER_100",
            "CBET_FLOP",
        ]
        .iter()
        .map(|s| ((*s).to_string(), (*s).to_string()))
        .collect();
        let mixed_refs: Vec<&str> = mixed.iter().map(|(_, rid)| rid.as_str()).collect();

        // Full-DB hybrid vs full StatEngine::compute_per_player_cancellable
        let hybrid_rows = try_stats_by_player_hybrid_fast_path(
            &db,
            &reg,
            &mixed,
            &qf,
            1,
            None,
            &|| false,
        )
        .unwrap()
        .expect("mixed summary + compact stats must hit hybrid fast-path");
        let vm_map = StatEngine::compute_per_player_cancellable(
            &db,
            &reg,
            &qf,
            &mixed_refs,
            1,
            None,
            &|| false,
        )
        .unwrap();

        assert_eq!(hybrid_rows.len(), vm_map.len());
        assert!(hybrid_rows
            .windows(2)
            .all(|w| (w[0].hands > w[1].hands)
                || (w[0].hands == w[1].hands && w[0].player_id < w[1].player_id)));

        for row in &hybrid_rows {
            let vm_stats = &vm_map[&row.player_id];
            for (k, _) in &mixed {
                let got = &row.stats[k];
                let exp = &vm_stats[k];
                assert_eq!(got.actions, exp.actions, "pid={} stat={k} actions", row.player_id);
                assert_eq!(got.opps, exp.opps, "pid={} stat={k} opps", row.player_id);
                match (got.value, exp.value) {
                    (Some(a), Some(b)) => assert!(
                        (a - b).abs() < 1e-9,
                        "pid={} stat={k} value {a} vs {b}",
                        row.player_id
                    ),
                    (a, b) => assert_eq!(a, b, "pid={} stat={k} value", row.player_id),
                }
                match (got.pct, exp.pct) {
                    (Some(a), Some(b)) => assert!(
                        (a - b).abs() < 1e-9,
                        "pid={} stat={k} pct {a} vs {b}",
                        row.player_id
                    ),
                    (a, b) => assert_eq!(a, b, "pid={} stat={k} pct", row.player_id),
                }
                assert!(
                    (got.net_bb_total - exp.net_bb_total).abs() < 1e-9,
                    "pid={} stat={k} net_bb_total {} vs {}",
                    row.player_id,
                    got.net_bb_total,
                    exp.net_bb_total
                );
                assert!(
                    (got.ev_from_node_bb_total - exp.ev_from_node_bb_total).abs() < 1e-9,
                    "pid={} stat={k} ev_from_node_bb_total {} vs {}",
                    row.player_id,
                    got.ev_from_node_bb_total,
                    exp.ev_from_node_bb_total
                );
            }
        }

        // Subset `only_pids` hybrid parity
        let subset: std::collections::HashSet<u64> =
            hybrid_rows.iter().take(2).map(|r| r.player_id).collect();
        let hybrid_sub = try_stats_by_player_hybrid_fast_path(
            &db,
            &reg,
            &mixed,
            &qf,
            1,
            Some(&subset),
            &|| false,
        )
        .unwrap()
        .expect("subset must hit hybrid fast-path");
        assert_eq!(hybrid_sub.len(), 2);
        for (a, b) in hybrid_sub.iter().zip(hybrid_rows.iter().take(2)) {
            assert_eq!(a.player_id, b.player_id);
            assert_eq!(serde_json::json!(a.stats), serde_json::json!(b.stats));
        }

        // Filtered query MUST bypass hybrid fast-path
        let mut filtered_qf = pd_stats::QueryFilter::default();
        filtered_qf.exclude_walks = true;
        assert!(
            try_stats_by_player_hybrid_fast_path(
                &db,
                &reg,
                &mixed,
                &filtered_qf,
                1,
                None,
                &|| false,
            )
            .unwrap()
            .is_none(),
            "filtered query must bypass hybrid fast-path"
        );

        // Parallel JSON serializer (> 2,048 rows) must be byte-for-byte identical to `serde_json::to_vec`!
        let mut big_players = Vec::with_capacity(4_200);
        for i in 0..4_200u64 {
            let tmpl = &hybrid_rows[(i as usize) % hybrid_rows.len()];
            let mut stats_clone = std::collections::BTreeMap::new();
            for (k, v) in &tmpl.stats {
                stats_clone.insert(
                    k.clone(),
                    PlayerStatCellDto {
                        value: v.value,
                        pct: v.pct,
                        actions: v.actions,
                        opps: v.opps,
                        ev_from_node_bb_total: v.ev_from_node_bb_total,
                        net_bb_total: v.net_bb_total,
                    },
                );
            }
            big_players.push(PlayerStatsRowDto {
                player_id: i + 1,
                room: tmpl.room.clone(),
                name: format!("Player_{i}_\"quote\""),
                hands: tmpl.hands,
                stats: stats_clone,
            });
        }
        let big_resp = StatsByPlayerResponse {
            eval_ms: 12.345,
            total_players: big_players.len(),
            players: big_players,
        };
        let fast_bytes = stats_by_player_json_bytes(&big_resp).unwrap();
        let ref_bytes = serde_json::to_vec(&big_resp).unwrap();
        assert_eq!(
            fast_bytes, ref_bytes,
            "parallel StatsByPlayerJson serializer must be 100% byte-identical to serde_json::to_vec"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
