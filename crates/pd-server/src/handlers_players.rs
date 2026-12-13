use crate::dto::{
    build_query_filter, h2n_room_id_to_room, parse_room, resolve_subject_global, strip_nul,
    strip_windows_unc_prefix_str, FilterSpec, SubjectSpec,
};
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, CancelOnDrop};
use axum::extract::{Path as AxumPath, Query, State};
use axum::Json;
use pd_h2n::{scan_h2n3_aliases_dir, scan_h2n3_config, CatalogAliasEntry};
use pd_model::{pf_flags, ActionKind, Currency, EventV2Rec, GameType, Room, Street, UNIT_SCALE};
use pd_stats::{StatEngine, Subject};
use pd_storage::{
    normalize_folder_path, AliasRecord, CohortRecord, CohortSummaryRecord, Database,
    PlayerSummaryQuery, PlayerSummaryRecord,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

// ============================================================================
// Fast Single-Pass Player Summary Aggregator (shared with AntiFraud)
// ============================================================================

#[derive(Clone, Copy, Debug, Default)]
pub struct PlayerQuickStats {
    pub hands: u64,
    pub vpip_opps: u64,
    pub vpip_acts: u64,
    pub pfr_acts: u64,
    pub net_bb: f64,
    pub ev_bb: f64,
}

impl PlayerQuickStats {
    pub fn vpip_pct(&self) -> Option<f64> {
        if self.vpip_opps == 0 {
            None
        } else {
            Some((self.vpip_acts as f64) * 100.0 / (self.vpip_opps as f64))
        }
    }

    pub fn pfr_pct(&self) -> Option<f64> {
        if self.vpip_opps == 0 {
            None
        } else {
            Some((self.pfr_acts as f64) * 100.0 / (self.vpip_opps as f64))
        }
    }

    pub fn bb_per_100(&self) -> Option<f64> {
        if self.hands == 0 {
            None
        } else {
            Some((self.net_bb / (self.hands as f64)) * 100.0)
        }
    }

    pub fn ev_bb_per_100(&self) -> Option<f64> {
        if self.hands == 0 {
            None
        } else {
            Some((self.ev_bb / (self.hands as f64)) * 100.0)
        }
    }
}

/// Strictly preflop-only VPIP/PFR check (avoids postflop leak; matches `hh888` & `pd-stats`).
#[inline]
fn preflop_acted_vpip_pfr(events: &[EventV2Rec], seat_idx: u8) -> (bool, bool, bool) {
    let mut acted = false;
    let mut vpip = false;
    let mut pfr = false;
    for ev in events {
        if ev.street != Street::Preflop as u8 {
            if ev.street > Street::Preflop as u8 {
                break;
            }
            continue;
        }
        if ev.actor_seat != seat_idx {
            continue;
        }
        let act = ActionKind::from_u8(ev.action);
        if act.is_decision() {
            acted = true;
            match act {
                ActionKind::Call => vpip = true,
                ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => {
                    vpip = true;
                    pfr = true;
                }
                _ => {}
            }
        }
    }
    (acted, vpip, pfr)
}

impl From<PlayerSummaryRecord> for PlayerQuickStats {
    fn from(s: PlayerSummaryRecord) -> Self {
        Self {
            hands: s.hands,
            vpip_opps: s.vpip_opps,
            vpip_acts: s.vpip_count,
            pfr_acts: s.pfr_count,
            net_bb: s.net_bb_sum,
            ev_bb: s.ev_bb_sum,
        }
    }
}

pub fn aggregate_all_player_quick_stats(db: &Database) -> HashMap<u64, PlayerQuickStats> {
    aggregate_all_player_quick_stats_cancellable(db, &AtomicBool::new(false)).unwrap_or_default()
}

pub fn aggregate_all_player_quick_stats_cancellable(
    db: &Database,
    cancel: &AtomicBool,
) -> ApiResult<HashMap<u64, PlayerQuickStats>> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("player quick stats scan cancelled"));
    }
    // Fast O(P) indexed read from incremental `meta.sqlite::player_summary` (< 5 ms even on 90M hands!)
    if !db.is_summary_dirty() && db.count_player_summaries().unwrap_or(0) > 0 {
        if let Ok(rows) = db.list_all_player_summaries_raw() {
            if !rows.is_empty() {
                let mut map = HashMap::with_capacity(rows.len());
                for row in rows {
                    map.insert(row.player_id, PlayerQuickStats::from(row));
                }
                return Ok(map);
            }
        }
    }

    // Legacy fallback only when opening an old read-only v1 DB without `player_summary`
    let mut map: HashMap<u64, PlayerQuickStats> = HashMap::new();
    for seg in db.segments() {
        if cancel.load(Ordering::Relaxed) {
            return Err(ApiError::cancelled("player quick stats scan cancelled"));
        }
        let hdr = seg.header();
        if hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
            continue;
        }
        let hands = seg.hands();
        if let Err(err) = seg.for_each_player_block_serial_cancellable(Some(cancel), |blk| {
            for rec in blk {
                if db.is_upload_tombstoned(rec.upload_id) {
                    continue;
                }
                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                    continue;
                };
                seg.with_hand_events(hand, |events| {
                    let (acted, vpip, pfr) = preflop_acted_vpip_pfr(events, rec.seat_idx);
                    let bb = hand.bb_units.max(1) as f64;
                    let entry = map.entry(rec.player_id).or_default();
                    entry.hands += 1;
                    if acted {
                        entry.vpip_opps += 1;
                        if vpip {
                            entry.vpip_acts += 1;
                        }
                        if pfr {
                            entry.pfr_acts += 1;
                        }
                    }
                    entry.net_bb += (rec.net_units as f64) / bb;
                    entry.ev_bb += (rec.ev_net_units as f64) / bb;
                });
            }
        }) {
            return Err(err.into());
        }
    }
    Ok(map)
}

const QUICK_STATS_MAX_FAST_SEGS: usize = 96;
const QUICK_STATS_MAX_FAST_HANDS: usize = 50_000;

#[inline]
fn accumulate_quick_stats_raw(
    st: &mut PlayerQuickStats,
    hand: &pd_model::HandRec,
    player: &pd_model::PlayerHandRec,
    events: &[EventV2Rec],
) {
    let bb = hand.bb_units.max(1) as f64;
    let (acted, vpip, pfr) = preflop_acted_vpip_pfr(events, player.seat_idx);
    st.hands += 1;
    if acted {
        st.vpip_opps += 1;
        if vpip {
            st.vpip_acts += 1;
        }
        if pfr {
            st.pfr_acts += 1;
        }
    }
    st.net_bb += (player.net_units as f64) / bb;
    st.ev_bb += (player.ev_net_units as f64) / bb;
}

#[inline]
fn accumulate_quick_stats_item(st: &mut PlayerQuickStats, item: pd_storage::PlayerHandItem<'_>) {
    accumulate_quick_stats_raw(st, item.hand, &item.player, item.events);
}

pub fn quick_stats_for_player(db: &Database, player_id: u64) -> PlayerQuickStats {
    // O(1) lookup from incremental `meta.sqlite::player_summary` (< 0.1 ms even on 90M hands!)
    // Bypass stale summaries whenever `is_summary_dirty()` is flagged (e.g. crashed import).
    if !db.is_summary_dirty() {
        if let Ok(Some(summary)) = db.get_player_summary(player_id) {
            return PlayerQuickStats::from(summary);
        }
        if db.count_player_summaries().unwrap_or(0) > 0 {
            return PlayerQuickStats::default();
        }
    }

    let mut st = PlayerQuickStats::default();
    db.for_each_player_hand(player_id, |item| accumulate_quick_stats_item(&mut st, item));
    st
}

fn collect_csr_hit_segments(
    db: &Database,
    candidate_indices: &[usize],
    player_id: u64,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<(Vec<usize>, usize)> {
    let segments = db.segments();
    let mut hits = Vec::new();
    let mut hands_cap = 0usize;
    for (idx, &seg_idx) in candidate_indices.iter().enumerate() {
        if (idx & 63) == 0 && is_cancelled() {
            return None;
        }
        let Some(seg) = segments.get(seg_idx) else {
            continue;
        };
        if let Some(entry) = seg.player_csr_entry(player_id) {
            if entry.count > 0 {
                hits.push(seg_idx);
                hands_cap = hands_cap.saturating_add(entry.count as usize);
            }
        }
    }
    Some((hits, hands_cap))
}

/// Cooperatively cancellable, bounded-work discipline-scoped quick stats for `player_id`.
///
/// Uses `O(1)` `meta.sqlite::player_summary` directly when the player has zero hands in segments
/// containing other disciplines, or subtracts the small non-target discipline subset (`summary - other`)
/// / scans only target segments directly when faster, bounded by `QUICK_STATS_MAX_FAST_SEGS` &
/// `QUICK_STATS_MAX_FAST_HANDS` so multi-hundred-million-hand DBs never stall Replayer opens.
/// Returns `None` if cancelled via `is_cancelled()`.
pub fn quick_stats_for_player_game_cancellable(
    db: &Database,
    player_id: u64,
    game_type: GameType,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<PlayerQuickStats> {
    if is_cancelled() {
        return None;
    }
    let gt_bit = 1u32 << (game_type as u8);
    let segments = db.segments();
    let mut other_segs: Vec<usize> = Vec::new();
    let mut target_segs: Vec<usize> = Vec::new();

    for (seg_idx, seg) in segments.iter().enumerate() {
        let hdr = seg.header();
        if hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
            continue;
        }
        if hdr.game_mask == 0 || (hdr.game_mask & !gt_bit) != 0 {
            other_segs.push(seg_idx);
        }
        if hdr.game_mask == 0 || (hdr.game_mask & gt_bit) != 0 {
            target_segs.push(seg_idx);
        }
    }

    if !db.is_summary_dirty() && other_segs.is_empty() {
        return Some(quick_stats_for_player(db, player_id));
    }

    let summary_opt = if db.is_summary_dirty() {
        None
    } else {
        db.get_player_summary(player_id).ok().flatten()
    };
    if summary_opt.is_none() && !db.is_summary_dirty() && db.count_player_summaries().unwrap_or(0) > 0 {
        return Some(PlayerQuickStats::default());
    }

    // Strategy A (`summary - non_target_hands`): check CSR only on `other_segs` (e.g. mixed segments)
    let mut other_plan: Option<(Vec<usize>, usize)> = None;
    if summary_opt.is_some() {
        let (hits, cap) = collect_csr_hit_segments(db, &other_segs, player_id, is_cancelled)?;
        if hits.is_empty() {
            return Some(PlayerQuickStats::from(summary_opt.unwrap()));
        }
        other_plan = Some((hits, cap));
    }

    let other_fits = other_plan
        .as_ref()
        .is_some_and(|(h, cap)| h.len() <= QUICK_STATS_MAX_FAST_SEGS && *cap <= QUICK_STATS_MAX_FAST_HANDS);

    // Strategy B (direct target scan): needed if no summary, if target side has fewer candidate segments,
    // or if Strategy A exceeded the fast budget.
    let mut target_plan: Option<(Vec<usize>, usize)> = None;
    if summary_opt.is_none() || target_segs.len() < other_segs.len() || !other_fits {
        let (hits, cap) = collect_csr_hit_segments(db, &target_segs, player_id, is_cancelled)?;
        if hits.is_empty() {
            return Some(PlayerQuickStats::default());
        }
        target_plan = Some((hits, cap));
    }

    let target_fits = target_plan
        .as_ref()
        .is_some_and(|(h, cap)| h.len() <= QUICK_STATS_MAX_FAST_SEGS && *cap <= QUICK_STATS_MAX_FAST_HANDS);

    // Pick whichever exact strategy stays within budget and touches fewer hands/segments
    let use_strategy_a = match (other_fits, target_fits) {
        (true, true) => {
            let (oh, ocap) = other_plan.as_ref().unwrap();
            let (th, tcap) = target_plan.as_ref().unwrap();
            (ocap, oh.len()) <= (tcap, th.len())
        }
        (true, false) => true,
        (false, true) => false,
        (false, false) => return Some(PlayerQuickStats::default()),
    };

    if use_strategy_a {
        let summary = summary_opt.unwrap();
        let (other_hits, _) = other_plan.unwrap();
        let mut other_st = PlayerQuickStats::default();
        let ok = db
            .scan_player_game_segments_cancellable(
                player_id,
                &other_hits,
                game_type,
                false,
                is_cancelled,
                |hand, rec, events| accumulate_quick_stats_raw(&mut other_st, hand, rec, events),
            )
            .ok()?;
        if !ok {
            return None;
        }
        let base = PlayerQuickStats::from(summary);
        let rem_hands = base.hands.saturating_sub(other_st.hands);
        if rem_hands == 0 {
            return Some(PlayerQuickStats::default());
        }
        let clean = |v: f64| if v.abs() < 1e-9 { 0.0 } else { v };
        Some(PlayerQuickStats {
            hands: rem_hands,
            vpip_opps: base.vpip_opps.saturating_sub(other_st.vpip_opps),
            vpip_acts: base.vpip_acts.saturating_sub(other_st.vpip_acts),
            pfr_acts: base.pfr_acts.saturating_sub(other_st.pfr_acts),
            net_bb: clean(base.net_bb - other_st.net_bb),
            ev_bb: clean(base.ev_bb - other_st.ev_bb),
        })
    } else {
        let (target_hits, _) = target_plan.unwrap();
        let mut st = PlayerQuickStats::default();
        let ok = db
            .scan_player_game_segments_cancellable(
                player_id,
                &target_hits,
                game_type,
                true,
                is_cancelled,
                |hand, rec, events| accumulate_quick_stats_raw(&mut st, hand, rec, events),
            )
            .ok()?;
        if !ok {
            return None;
        }
        Some(st)
    }
}

/// Discipline-scoped quick stats for `player_id` (used by Replayer seat tooltips so mixed NLH + PLO4
/// databases never blend VPIP/PFR across disciplines, while single-discipline DBs stay O(1) via `player_summary`).
pub fn quick_stats_for_player_game(
    db: &Database,
    player_id: u64,
    game_type: GameType,
) -> PlayerQuickStats {
    quick_stats_for_player_game_cancellable(db, player_id, game_type, &|| false).unwrap_or_default()
}

// ============================================================================
// GET /api/players
// ============================================================================

#[derive(Deserialize)]
pub struct ListPlayersQuery {
    pub player_id: Option<u64>,
    pub q: Option<String>,
    pub room: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub sort: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PlayerListItemDto {
    pub player_id: u64,
    pub room: String,
    pub room_id: u8,
    pub name: String,
    pub hands: u64,
    pub vpip_pct: Option<f64>,
    pub pfr_pct: Option<f64>,
    pub net_bb: f64,
    pub ev_bb: f64,
    pub bb_per_100: Option<f64>,
    pub ev_bb_per_100: Option<f64>,
    pub mark: Option<String>,
    pub note: String,
}

#[derive(Serialize)]
pub struct ListPlayersResponse {
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub players: Vec<PlayerListItemDto>,
}

pub async fn list_players(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ListPlayersQuery>,
) -> ApiResult<Json<ListPlayersResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let room_filter = match params.room.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(r) => Some(parse_room(r)?),
        None => None,
    };
    let query_needle = params
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let limit = params.limit.unwrap_or(50).clamp(1, 2000);
    let offset = params.offset.unwrap_or(0);
    let sort_by = params
        .sort
        .unwrap_or_else(|| "hands".to_string())
        .to_ascii_lowercase();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<ListPlayersResponse> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;

        // Direct O(1) lookup by `player_id` (avoids 25-row search blind spots on large DBs)
        if let Some(pid) = params.player_id {
            let Some(p) = db.get_player(pid)? else {
                return Ok(ListPlayersResponse {
                    total: 0,
                    limit,
                    offset,
                    players: Vec::new(),
                });
            };
            if room_filter.is_some_and(|rf| rf as u8 != p.room_id) {
                return Ok(ListPlayersResponse {
                    total: 0,
                    limit,
                    offset,
                    players: Vec::new(),
                });
            }
            let room = Room::from_u8(p.room_id);
            let (mark, note) = db
                .get_player_mark(room, &p.name)?
                .map(|m| (Some(m.mark), m.note))
                .unwrap_or((None, String::new()));
            let st = if !db.is_summary_dirty() && db.count_player_summaries()? > 0 {
                db.get_player_summary(pid)?
                    .map(PlayerQuickStats::from)
                    .unwrap_or_default()
            } else if db.player_hand_count(pid) <= QUICK_STATS_MAX_FAST_HANDS as u64 {
                quick_stats_for_player(&db, pid)
            } else {
                db.get_player_summary(pid)?
                    .map(PlayerQuickStats::from)
                    .unwrap_or(PlayerQuickStats {
                        hands: db.player_hand_count(pid),
                        ..PlayerQuickStats::default()
                    })
            };
            return Ok(ListPlayersResponse {
                total: 1,
                limit,
                offset,
                players: vec![PlayerListItemDto {
                    player_id: p.player_id,
                    room: room.as_str().to_string(),
                    room_id: p.room_id,
                    name: p.name,
                    hands: st.hands,
                    vpip_pct: st.vpip_pct(),
                    pfr_pct: st.pfr_pct(),
                    net_bb: st.net_bb,
                    ev_bb: st.ev_bb,
                    bb_per_100: st.bb_per_100(),
                    ev_bb_per_100: st.ev_bb_per_100(),
                    mark,
                    note,
                }],
            });
        }

        // Primary O(log P) path: read directly from incremental `meta.sqlite::player_summary` (< 5 ms on 90M hands!)
        let summary_count = db.count_player_summaries()?;
        if !db.is_summary_dirty() && (summary_count > 0 || db.fast_live_hand_count() == 0) {
            let page = db.query_player_summaries(&PlayerSummaryQuery {
                room_id: room_filter.map(|r| r as u8),
                name_contains: query_needle.as_deref(),
                min_hands: None,
                sort_by: &sort_by,
                limit,
                offset,
            })?;
            let page_pairs: Vec<(u8, String)> = page
                .rows
                .iter()
                .map(|row| (row.room_id, row.name.clone()))
                .collect();
            let marks: HashMap<(u8, String), (String, String)> = db
                .get_player_marks_for_players(&page_pairs)?
                .into_iter()
                .map(|m| ((m.room_id, m.player_name), (m.mark, m.note)))
                .collect();
            let players: Vec<PlayerListItemDto> = page
                .rows
                .into_iter()
                .map(|row| {
                    let s = row.summary;
                    let (mark, note) = marks
                        .get(&(row.room_id, row.name.clone()))
                        .map(|(m, n)| (Some(m.clone()), n.clone()))
                        .unwrap_or((None, String::new()));
                    let room = Room::from_u8(row.room_id);
                    PlayerListItemDto {
                        player_id: row.player_id,
                        room: room.as_str().to_string(),
                        room_id: row.room_id,
                        name: row.name,
                        hands: s.hands,
                        vpip_pct: s.vpip_pct(),
                        pfr_pct: s.pfr_pct(),
                        net_bb: s.net_bb_sum,
                        ev_bb: s.ev_bb_sum,
                        bb_per_100: s.bb_per_100(),
                        ev_bb_per_100: s.ev_bb_per_100(),
                        mark,
                        note,
                    }
                })
                .collect();
            return Ok(ListPlayersResponse {
                total: page.total as usize,
                limit,
                offset,
                players,
            });
        }

        // Legacy fallback for read-only v1 DBs without populated `player_summary`
        let quick = aggregate_all_player_quick_stats(&db);
        let query_lower = query_needle.as_deref().map(|s| s.to_ascii_lowercase());
        let raw_players = db.list_players(room_filter, None, 250_000, 0)?;
        let mut items: Vec<PlayerListItemDto> = Vec::with_capacity(raw_players.len());
        for p in raw_players {
            if let Some(ref needle) = query_lower {
                if !p.name.to_ascii_lowercase().contains(needle) {
                    continue;
                }
            }
            let st = quick.get(&p.player_id).copied().unwrap_or_default();
            let room = Room::from_u8(p.room_id);
            items.push(PlayerListItemDto {
                player_id: p.player_id,
                room: room.as_str().to_string(),
                room_id: p.room_id,
                name: p.name,
                hands: st.hands,
                vpip_pct: st.vpip_pct(),
                pfr_pct: st.pfr_pct(),
                net_bb: st.net_bb,
                ev_bb: st.ev_bb,
                bb_per_100: st.bb_per_100(),
                ev_bb_per_100: st.ev_bb_per_100(),
                mark: None,
                note: String::new(),
            });
        }

        match sort_by.as_str() {
            "name" => items.sort_by(|a, b| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            }),
            "net_bb" => items.sort_by(|a, b| {
                b.net_bb
                    .total_cmp(&a.net_bb)
                    .then_with(|| b.hands.cmp(&a.hands))
            }),
            "ev_bb" => items.sort_by(|a, b| {
                b.ev_bb
                    .total_cmp(&a.ev_bb)
                    .then_with(|| b.hands.cmp(&a.hands))
            }),
            _ => items.sort_by(|a, b| b.hands.cmp(&a.hands).then_with(|| a.name.cmp(&b.name))),
        }

        let total = items.len();
        let mut page: Vec<PlayerListItemDto> = items.into_iter().skip(offset).take(limit).collect();
        let page_pairs: Vec<(u8, String)> = page
            .iter()
            .map(|p| (p.room_id, p.name.clone()))
            .collect();
        let marks: HashMap<(u8, String), (String, String)> = db
            .get_player_marks_for_players(&page_pairs)?
            .into_iter()
            .map(|m| ((m.room_id, m.player_name), (m.mark, m.note)))
            .collect();
        for p in &mut page {
            if let Some((m, n)) = marks.get(&(p.room_id, p.name.clone())) {
                p.mark = Some(m.clone());
                p.note = n.clone();
            }
        }

        Ok(ListPlayersResponse {
            total,
            limit,
            offset,
            players: page,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// Aliases CRUD + H2N3 `.alias` Import
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AliasMemberDto {
    #[serde(default)]
    pub player_id: Option<u64>,
    #[serde(default)]
    pub room: Option<String>,
    #[serde(default)]
    pub room_id: Option<u8>,
    #[serde(default, alias = "name")]
    pub player_name: Option<String>,
    #[serde(default)]
    pub min_timestamp_utc: Option<i64>,
    #[serde(default)]
    pub max_timestamp_utc: Option<i64>,
    /// Live hand count for this member in the currently active DB (read-only output).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hands: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AliasDto {
    pub alias_id: i64,
    pub name: String,
    pub members: Vec<AliasMemberDto>,
    pub matched_members: usize,
    pub total_hands: u64,
    pub folder: String,
    pub created_at: i64,
}

fn member_hands_in_db(db: &Database, pid: u64, has_summary_rows: bool, allow_scan_fallback: bool) -> u64 {
    if let Ok(Some(sum)) = db.get_player_summary(pid) {
        return sum.hands;
    }
    if !has_summary_rows && allow_scan_fallback {
        let mut count = 0u64;
        db.for_each_player_hand(pid, |_| count += 1);
        return count;
    }
    0
}

fn prewarm_alias_member_caches(
    db: &Database,
    pairs: &[(u8, String)],
    extra_pids: &[u64],
    has_summary_rows: bool,
    pid_cache: &mut HashMap<(u8, String), Option<u64>>,
    hands_cache: &mut HashMap<u64, u64>,
) -> ApiResult<()> {
    let mut missing_pairs: Vec<(u8, String)> = Vec::new();
    for (rid, raw_name) in pairs {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = (*rid, trimmed.to_ascii_lowercase());
        if !pid_cache.contains_key(&key) {
            missing_pairs.push((*rid, trimmed.to_string()));
        }
    }
    if !missing_pairs.is_empty() {
        let resolved = db.resolve_players_batch(&missing_pairs)?;
        for (rid, trimmed) in missing_pairs {
            let key = (rid, trimmed.to_ascii_lowercase());
            let pid_opt = resolved.get(&key).copied();
            pid_cache.insert(key, pid_opt);
        }
    }
    if has_summary_rows {
        let mut need_pids: Vec<u64> = Vec::new();
        for pid_opt in pid_cache.values() {
            if let Some(pid) = *pid_opt {
                if !hands_cache.contains_key(&pid) {
                    need_pids.push(pid);
                }
            }
        }
        for &pid in extra_pids {
            if pid > 0 && !hands_cache.contains_key(&pid) {
                need_pids.push(pid);
            }
        }
        if !need_pids.is_empty() {
            let summaries = db.get_player_summaries_batch(&need_pids)?;
            for pid in need_pids {
                let h = summaries.get(&pid).map_or(0, |s| s.hands);
                hands_cache.insert(pid, h);
            }
        }
    }
    Ok(())
}

fn collect_alias_record_pairs(
    recs: &[AliasRecord],
) -> (Vec<(u8, String)>, Vec<u64>) {
    let mut pairs = Vec::new();
    let mut extra_pids = Vec::new();
    for rec in recs {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&rec.members_json) else {
            continue;
        };
        let Some(arr) = val.as_array() else {
            continue;
        };
        for item in arr {
            if let Some(pid) = item.as_u64() {
                if pid > 0 {
                    extra_pids.push(pid);
                }
            } else if let Some(obj) = item.as_object() {
                let rid_opt = obj.get("room_id").and_then(|v| v.as_u64()).map(|v| v as u8);
                let pname = obj
                    .get("player_name")
                    .or_else(|| obj.get("name"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let (Some(rid), Some(n)) = (rid_opt, pname) {
                    if Room::from_u8(rid) != Room::Unknown {
                        pairs.push((rid, n.to_string()));
                    }
                } else if let Some(pid) = obj.get("player_id").and_then(|v| v.as_u64()) {
                    if pid > 0 {
                        extra_pids.push(pid);
                    }
                }
            }
        }
    }
    (pairs, extra_pids)
}

fn member_hands_in_db_cached(
    db: &Database,
    pid: u64,
    has_summary_rows: bool,
    allow_scan_fallback: bool,
    hands_cache: &mut HashMap<u64, u64>,
) -> u64 {
    if let Some(&h) = hands_cache.get(&pid) {
        return h;
    }
    let h = member_hands_in_db(db, pid, has_summary_rows, allow_scan_fallback);
    hands_cache.insert(pid, h);
    h
}

fn alias_record_to_dto_cached(
    db_opt: Option<&Database>,
    rec: AliasRecord,
    has_summary_rows: bool,
    allow_scan_fallback: bool,
    pid_cache: &mut HashMap<(u8, String), Option<u64>>,
    hands_cache: &mut HashMap<u64, u64>,
) -> AliasDto {
    let val: serde_json::Value =
        serde_json::from_str(&rec.members_json).unwrap_or(serde_json::json!([]));
    let mut members = Vec::new();
    let mut matched_members = 0usize;
    let mut total_hands = 0u64;
    let mut seen_pids: HashSet<u64> = HashSet::new();

    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(pid) = item.as_u64() {
                let (room_s, pname, rid, resolved_pid, hands) = match db_opt {
                    Some(db) => match db.player_name_owned(pid) {
                        Some((r, n)) => {
                            let h = member_hands_in_db_cached(
                                db,
                                pid,
                                has_summary_rows,
                                allow_scan_fallback,
                                hands_cache,
                            );
                            if seen_pids.insert(pid) {
                                matched_members += 1;
                                total_hands = total_hands.saturating_add(h);
                            }
                            (
                                Some(r.as_str().to_string()),
                                Some(n),
                                Some(r as u8),
                                Some(pid),
                                Some(h),
                            )
                        }
                        None => (None, None, None, None, None),
                    },
                    None => (None, None, None, Some(pid), None),
                };
                members.push(AliasMemberDto {
                    player_id: resolved_pid,
                    room: room_s,
                    room_id: rid,
                    player_name: pname,
                    min_timestamp_utc: None,
                    max_timestamp_utc: None,
                    hands,
                });
            } else if let Some(obj) = item.as_object() {
                let stored_pid = obj.get("player_id").and_then(|v| v.as_u64());
                let mut rid_opt = obj.get("room_id").and_then(|v| v.as_u64()).map(|v| v as u8);
                let mut room_s = obj.get("room").and_then(|v| v.as_str()).map(String::from);
                if rid_opt.is_none() {
                    if let Some(ref rs) = room_s {
                        if let Ok(r) = parse_room(rs) {
                            rid_opt = Some(r as u8);
                        }
                    }
                }
                let mut pname = obj
                    .get("player_name")
                    .or_else(|| obj.get("name"))
                    .and_then(|v| v.as_str())
                    .map(String::from);

                let (resolved_pid, hands) = match db_opt {
                    Some(db) => {
                        // Cross-DB safe resolution: ALWAYS resolve by `(room_id, name)` FIRST so
                        // global aliases match the exact right player in any `.pddb`!
                        let pid = if let (Some(rid), Some(n)) = (rid_opt, pname.as_deref()) {
                            let room = Room::from_u8(rid);
                            if room != Room::Unknown {
                                let cache_key = (rid, n.trim().to_ascii_lowercase());
                                if let Some(&cached_pid) = pid_cache.get(&cache_key) {
                                    cached_pid
                                } else {
                                    let resolved = db.resolve_player_id(room, n).ok().flatten();
                                    pid_cache.insert(cache_key, resolved);
                                    resolved
                                }
                            } else {
                                None
                            }
                        } else if let Some(p) = stored_pid {
                            if let Some((r, n)) = db.player_name_owned(p) {
                                rid_opt.get_or_insert(r as u8);
                                room_s.get_or_insert_with(|| r.as_str().to_string());
                                pname.get_or_insert(n);
                                Some(p)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(p) = pid {
                            if rid_opt.is_none() || pname.is_none() || room_s.is_none() {
                                if let Some((r, n)) = db.player_name_owned(p) {
                                    rid_opt.get_or_insert(r as u8);
                                    room_s.get_or_insert_with(|| r.as_str().to_string());
                                    pname.get_or_insert(n);
                                }
                            }
                            let h = member_hands_in_db_cached(
                                db,
                                p,
                                has_summary_rows,
                                allow_scan_fallback,
                                hands_cache,
                            );
                            if seen_pids.insert(p) {
                                matched_members += 1;
                                total_hands = total_hands.saturating_add(h);
                            }
                            (Some(p), Some(h))
                        } else {
                            (None, Some(0))
                        }
                    }
                    None => (stored_pid, None),
                };

                if room_s.is_none() {
                    if let Some(rid) = rid_opt {
                        room_s = Some(Room::from_u8(rid).as_str().to_string());
                    }
                }
                members.push(AliasMemberDto {
                    player_id: resolved_pid,
                    room: room_s,
                    room_id: rid_opt,
                    player_name: pname,
                    min_timestamp_utc: obj.get("min_timestamp_utc").and_then(|v| v.as_i64()),
                    max_timestamp_utc: obj.get("max_timestamp_utc").and_then(|v| v.as_i64()),
                    hands,
                });
            }
        }
    }
    // Sort members by hands descending so the most-played accounts appear first everywhere
    members.sort_by(|a, b| {
        b.hands
            .unwrap_or(0)
            .cmp(&a.hands.unwrap_or(0))
            .then_with(|| b.player_id.is_some().cmp(&a.player_id.is_some()))
            .then_with(|| {
                a.player_name
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .cmp(&b.player_name.as_deref().unwrap_or("").to_ascii_lowercase())
            })
    });

    AliasDto {
        alias_id: rec.alias_id,
        name: rec.name,
        members,
        matched_members,
        total_hands,
        folder: rec.folder,
        created_at: rec.created_at,
    }
}

#[derive(Serialize)]
pub struct ListAliasesResponse {
    pub aliases: Vec<AliasDto>,
    #[serde(default)]
    pub folders: Vec<String>,
}

pub async fn list_aliases(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ListAliasesResponse>> {
    let active_opt = state.active_db().ok();
    let state_cl = state.clone();
    let (aliases, folders) = tokio::task::spawn_blocking(move || -> ApiResult<(Vec<AliasDto>, Vec<String>)> {
        let db_guard = match active_opt {
            Some((ref p, ref db_arc)) => {
                let db = db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                let _ = state_cl.migrate_legacy_db_aliases_if_needed(&db, p);
                Some(db)
            }
            None => None,
        };
        let (recs, folders) = {
            let cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            (cfg.list_aliases()?, cfg.list_alias_folders()?)
        };
        let db_opt = db_guard.as_deref();
        let (has_summary_rows, allow_scan_fallback) = match db_opt {
            Some(db) => {
                let cnt = db.count_player_summaries().unwrap_or(0);
                (cnt > 0, cnt == 0 && db.fast_live_hand_count() <= 50_000)
            }
            None => (false, false),
        };
        let mut pid_cache: HashMap<(u8, String), Option<u64>> = HashMap::new();
        let mut hands_cache: HashMap<u64, u64> = HashMap::new();
        if let Some(db) = db_opt {
            let (pairs, extra_pids) = collect_alias_record_pairs(&recs);
            prewarm_alias_member_caches(
                db,
                &pairs,
                &extra_pids,
                has_summary_rows,
                &mut pid_cache,
                &mut hands_cache,
            )?;
        }
        let mut out: Vec<AliasDto> = recs
            .into_iter()
            .map(|r| {
                alias_record_to_dto_cached(
                    db_opt,
                    r,
                    has_summary_rows,
                    allow_scan_fallback,
                    &mut pid_cache,
                    &mut hands_cache,
                )
            })
            .collect();
        // Sort aliases by total hands descending (same order as Players list!)
        out.sort_by(|a, b| {
            b.total_hands
                .cmp(&a.total_hands)
                .then_with(|| b.matched_members.cmp(&a.matched_members))
                .then_with(|| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                })
        });
        Ok((out, folders))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(ListAliasesResponse { aliases, folders }))
}

#[derive(Deserialize)]
pub struct UpsertAliasRequest {
    #[serde(default)]
    pub alias_id: Option<i64>,
    pub name: String,
    #[serde(default)]
    pub members: Vec<AliasMemberDto>,
    #[serde(default)]
    pub folder: Option<String>,
}

pub async fn upsert_alias(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpsertAliasRequest>,
) -> ApiResult<Json<AliasDto>> {
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("alias name cannot be empty"));
    }
    let active_opt = state.active_db().ok();
    let state_cl = state.clone();
    let dto = tokio::task::spawn_blocking(move || -> ApiResult<AliasDto> {
        let db_guard = match active_opt {
            Some((_, ref db_arc)) => Some(
                db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?,
            ),
            None => None,
        };
        let db_opt = db_guard.as_deref();
        let (has_summary_rows, allow_scan_fallback) = match db_opt {
            Some(db) => {
                let cnt = db.count_player_summaries().unwrap_or(0);
                (cnt > 0, cnt == 0 && db.fast_live_hand_count() <= 50_000)
            }
            None => (false, false),
        };
        let mut pid_cache: HashMap<(u8, String), Option<u64>> = HashMap::new();
        let mut hands_cache: HashMap<u64, u64> = HashMap::new();

        let mut normalized_inputs = Vec::with_capacity(req.members.len());
        let mut resolve_pairs: Vec<(u8, String)> = Vec::new();
        let mut known_pids: Vec<u64> = Vec::new();
        for m in req.members {
            let room_enum = match (&m.room, m.room_id) {
                (Some(rs), _) if !rs.trim().is_empty() => Some(parse_room(rs)?),
                (_, Some(rid)) => Some(Room::from_u8(rid)),
                _ => None,
            };
            let pname = m.player_name.filter(|s| !s.trim().is_empty());
            if let (Some(r), Some(n)) = (room_enum, &pname) {
                if r != Room::Unknown {
                    resolve_pairs.push((r as u8, n.clone()));
                }
            } else if let Some(p) = m.player_id {
                if p > 0 {
                    known_pids.push(p);
                }
            }
            normalized_inputs.push((m.player_id, room_enum, pname, m.min_timestamp_utc, m.max_timestamp_utc));
        }
        if let Some(db) = db_opt {
            prewarm_alias_member_caches(
                db,
                &resolve_pairs,
                &known_pids,
                has_summary_rows,
                &mut pid_cache,
                &mut hands_cache,
            )?;
        }

        // Normalize members JSON so global aliases always carry portable `(room_id, room, name)`
        // and resolve cleanly across ALL databases & restarts!
        let mut serialized_members = Vec::with_capacity(normalized_inputs.len());
        for (mut pid, room_enum, mut pname, min_ts, max_ts) in normalized_inputs {
            let mut room_id = room_enum.map(|r| r as u8);
            if let Some(db) = db_opt {
                if let (Some(r), Some(n)) = (room_enum, &pname) {
                    if r != Room::Unknown {
                        let key = (r as u8, n.trim().to_ascii_lowercase());
                        pid = pid_cache.get(&key).copied().flatten();
                    }
                } else if let Some(p) = pid {
                    if let Some((r, n)) = db.player_name_owned(p) {
                        room_id.get_or_insert(r as u8);
                        pname.get_or_insert(n);
                    }
                }
            }
            serialized_members.push(serde_json::json!({
                "player_id": pid,
                "room_id": room_id,
                "room": room_id.map(|id| Room::from_u8(id).as_str()),
                "name": pname,
                "player_name": pname,
                "min_timestamp_utc": min_ts,
                "max_timestamp_utc": max_ts,
            }));
        }
        let members_json = serde_json::to_string(&serialized_members)?;

        let rec = {
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            if let Some(aid) = req.alias_id {
                if !cfg.update_alias_with_folder(
                    aid,
                    &name,
                    &members_json,
                    req.folder.as_deref(),
                )? {
                    return Err(ApiError::not_found(format!("alias {aid} not found")));
                }
                cfg.get_alias(aid)?
                    .ok_or_else(|| ApiError::not_found(format!("alias {aid} not found")))?
            } else {
                cfg.upsert_alias_with_folder(&name, &members_json, req.folder.as_deref())?
            }
        };
        state_cl.invalidate_eval_caches_only();
        Ok(alias_record_to_dto_cached(
            db_opt,
            rec,
            has_summary_rows,
            allow_scan_fallback,
            &mut pid_cache,
            &mut hands_cache,
        ))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(dto))
}

#[derive(Serialize)]
pub struct DeleteAliasResponse {
    pub deleted: bool,
    pub alias_id: i64,
}

pub async fn delete_alias(
    State(state): State<Arc<AppState>>,
    AxumPath(alias_id): AxumPath<i64>,
) -> ApiResult<Json<DeleteAliasResponse>> {
    let state_cl = state.clone();
    let deleted = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        let deleted = {
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.delete_alias(alias_id)?
        };
        if deleted {
            state_cl.invalidate_eval_caches_only();
        }
        Ok(deleted)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(DeleteAliasResponse { deleted, alias_id }))
}

#[derive(Deserialize)]
pub struct BatchDeleteAliasesRequest {
    #[serde(default)]
    pub alias_ids: Vec<i64>,
}

#[derive(Serialize)]
pub struct BatchDeleteAliasesResponse {
    pub deleted_count: usize,
    pub requested_count: usize,
}

pub async fn batch_delete_aliases(
    State(state): State<Arc<AppState>>,
    Json(req): Json<BatchDeleteAliasesRequest>,
) -> ApiResult<Json<BatchDeleteAliasesResponse>> {
    let requested_count = req.alias_ids.len();
    let ids = req.alias_ids;
    let state_cl = state.clone();
    let deleted_count = tokio::task::spawn_blocking(move || -> ApiResult<usize> {
        let deleted_count = {
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.delete_aliases_batch(&ids)?
        };
        if deleted_count > 0 {
            state_cl.invalidate_eval_caches_only();
        }
        Ok(deleted_count)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(BatchDeleteAliasesResponse {
        deleted_count,
        requested_count,
    }))
}

#[derive(Deserialize)]
pub struct BatchMoveAliasesFolderRequest {
    #[serde(default)]
    pub alias_ids: Vec<i64>,
    #[serde(default)]
    pub folder: String,
}

#[derive(Serialize)]
pub struct BatchMoveFolderResponse {
    pub updated_count: usize,
    pub folder: String,
    pub folders: Vec<String>,
}

pub async fn batch_move_aliases_folder(
    State(state): State<Arc<AppState>>,
    Json(req): Json<BatchMoveAliasesFolderRequest>,
) -> ApiResult<Json<BatchMoveFolderResponse>> {
    let ids = req.alias_ids;
    let folder = normalize_folder_path(&req.folder);
    let folder_cl = folder.clone();
    let state_cl = state.clone();
    let (updated_count, folders) = tokio::task::spawn_blocking(move || -> ApiResult<(usize, Vec<String>)> {
        let mut cfg = state_cl
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        let updated = cfg.set_aliases_folder_batch(&ids, &folder_cl)?;
        let folders = cfg.list_alias_folders()?;
        Ok((updated, folders))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(BatchMoveFolderResponse {
        updated_count,
        folder,
        folders,
    }))
}

#[derive(Clone, Debug)]
pub(crate) struct ConsolidatedH2nPlayer {
    pub nickname: String,
    pub room_id: i32,
    pub room_name: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ConsolidatedH2nAlias {
    pub id: i32,
    pub name: String,
    pub file_count: usize,
    pub players: Vec<ConsolidatedH2nPlayer>,
}

fn alias_display_name(entry: &CatalogAliasEntry) -> String {
    let clean = strip_nul(&entry.alias.header.name);
    let trimmed = clean.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    entry
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|stem| stem.split('[').next().unwrap_or(stem).trim().to_string())
        .unwrap_or_default()
}

/// Consolidates decoded H2N3 `.alias`/`.aliasl` files without losing colliding-ID aliases,
/// merging duplicate-name files (newest/richest first) and trimming whitespace/NUL from nicknames.
pub(crate) fn consolidate_h2n_alias_entries(
    entries: &[CatalogAliasEntry],
) -> Vec<ConsolidatedH2nAlias> {
    let mut grouped: HashMap<String, Vec<&CatalogAliasEntry>> = HashMap::new();
    for entry in entries {
        let name = alias_display_name(entry);
        if name.is_empty() {
            continue;
        }
        grouped
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push(entry);
    }

    let mut out = Vec::with_capacity(grouped.len());
    for (_, mut group) in grouped {
        group.sort_by(|a, b| {
            b.mtime_secs
                .cmp(&a.mtime_secs)
                .then_with(|| b.alias.players.len().cmp(&a.alias.players.len()))
                .then_with(|| a.path.cmp(&b.path))
        });
        let primary = group[0];
        let display_name = alias_display_name(primary);
        let file_count = group.len();
        let mut seen_members: HashSet<(u8, i32, String)> = HashSet::new();
        let mut players = Vec::new();
        for entry in group {
            for p in &entry.alias.players {
                let nick_clean = strip_nul(&p.nickname);
                let nick = nick_clean.trim();
                if nick.is_empty() {
                    continue;
                }
                let room = h2n_room_id_to_room(p.room_id);
                let dedup_key = if room != Room::Unknown {
                    (room as u8, 0i32, nick.to_ascii_lowercase())
                } else {
                    (0u8, p.room_id, nick.to_ascii_lowercase())
                };
                if !seen_members.insert(dedup_key) {
                    continue;
                }
                players.push(ConsolidatedH2nPlayer {
                    nickname: nick.to_string(),
                    room_id: p.room_id,
                    room_name: strip_nul(&p.room_name).trim().to_string(),
                });
            }
        }
        out.push(ConsolidatedH2nAlias {
            id: primary.alias.header.id,
            name: display_name,
            file_count,
            players,
        });
    }
    out.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    out
}

#[derive(Deserialize, Default)]
pub struct ScanH2nAliasesRequest {
    #[serde(default)]
    pub config_path: Option<String>,
}

#[derive(Serialize)]
pub struct ScanH2nAliasItemDto {
    pub id: i32,
    pub name: String,
    pub player_count: usize,
    pub matched_players: usize,
    pub total_hands: u64,
    pub already_imported: bool,
    pub file_count: usize,
    pub sample_players: Vec<String>,
}

#[derive(Serialize)]
pub struct ScanH2nAliasesResponse {
    pub config_path: String,
    pub aliases_dir: String,
    pub scan_ms: f64,
    pub alias_files: usize,
    pub failures: usize,
    pub db_loaded: bool,
    pub aliases: Vec<ScanH2nAliasItemDto>,
}

pub async fn scan_h2n_aliases(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ScanH2nAliasesRequest>,
) -> ApiResult<Json<ScanH2nAliasesResponse>> {
    let active_opt = state.active_db().ok();
    let cfg_path = req
        .config_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.effective_h2n_config_dir());
    let state_cl = state.clone();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<ScanH2nAliasesResponse> {
        let t0 = Instant::now();
        let (aliases_dir, entries, failures) = scan_h2n3_aliases_dir(&cfg_path)?;
        let alias_files = entries.len();
        let consolidated = consolidate_h2n_alias_entries(&entries);

        let existing_names: HashSet<String> = {
            let cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.list_aliases()?
                .into_iter()
                .map(|a| a.name.trim().to_ascii_lowercase())
                .collect()
        };

        let db_guard = match active_opt {
            Some((_, ref db_arc)) => Some(
                db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?,
            ),
            None => None,
        };
        let db_opt = db_guard.as_deref();
        let (has_summary_rows, allow_scan_fallback) = match db_opt {
            Some(db) => {
                let cnt = db.count_player_summaries().unwrap_or(0);
                (cnt > 0, cnt == 0 && db.fast_live_hand_count() <= 50_000)
            }
            None => (false, false),
        };
        let mut pid_cache: HashMap<(u8, String), Option<u64>> = HashMap::new();
        let mut hands_cache: HashMap<u64, u64> = HashMap::new();

        let mut aliases = Vec::with_capacity(consolidated.len());
        for al in consolidated {
            let mut seen_pids: HashSet<u64> = HashSet::new();
            let mut matched_players = 0usize;
            let mut total_hands = 0u64;
            let mut ranked_samples: Vec<(bool, u64, String)> = Vec::with_capacity(al.players.len());

            for p in &al.players {
                let room = h2n_room_id_to_room(p.room_id);
                let pid = match db_opt {
                    Some(db) if room != Room::Unknown => {
                        let key = (room as u8, p.nickname.to_ascii_lowercase());
                        if let Some(&cached) = pid_cache.get(&key) {
                            cached
                        } else {
                            let resolved = db.resolve_player_id(room, &p.nickname)?;
                            pid_cache.insert(key, resolved);
                            resolved
                        }
                    }
                    _ => None,
                };
                if let (Some(db), Some(p_id)) = (db_opt, pid) {
                    let h = member_hands_in_db_cached(
                        db,
                        p_id,
                        has_summary_rows,
                        allow_scan_fallback,
                        &mut hands_cache,
                    );
                    if seen_pids.insert(p_id) {
                        matched_players += 1;
                        total_hands = total_hands.saturating_add(h);
                    }
                    ranked_samples.push((true, h, p.nickname.clone()));
                } else {
                    ranked_samples.push((false, 0, p.nickname.clone()));
                }
            }

            ranked_samples.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.2.to_ascii_lowercase().cmp(&b.2.to_ascii_lowercase()))
            });
            let sample_players: Vec<String> = ranked_samples
                .into_iter()
                .take(4)
                .map(|(_, _, n)| n)
                .collect();
            let already_imported = existing_names.contains(&al.name.to_ascii_lowercase());

            aliases.push(ScanH2nAliasItemDto {
                id: al.id,
                name: al.name,
                player_count: al.players.len(),
                matched_players,
                total_hands,
                already_imported,
                file_count: al.file_count,
                sample_players,
            });
        }

        aliases.sort_by(|a, b| {
            b.total_hands
                .cmp(&a.total_hands)
                .then_with(|| b.matched_players.cmp(&a.matched_players))
                .then_with(|| b.player_count.cmp(&a.player_count))
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });

        Ok(ScanH2nAliasesResponse {
            config_path: strip_windows_unc_prefix_str(&cfg_path.display().to_string()),
            aliases_dir: strip_windows_unc_prefix_str(&aliases_dir.display().to_string()),
            scan_ms: t0.elapsed().as_secs_f64() * 1000.0,
            alias_files,
            failures: failures.len(),
            db_loaded: db_opt.is_some(),
            aliases,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Deserialize)]
pub struct ImportH2nAliasesRequest {
    #[serde(default)]
    pub config_path: Option<String>,
    #[serde(default)]
    pub alias_names: Vec<String>,
}

#[derive(Serialize)]
pub struct ImportH2nAliasesResponse {
    pub imported: usize,
    pub skipped: usize,
    pub total_member_links: usize,
    pub aliases: Vec<AliasDto>,
}

pub async fn import_h2n_aliases(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ImportH2nAliasesRequest>,
) -> ApiResult<Json<ImportH2nAliasesResponse>> {
    let active_opt = state.active_db().ok();
    let cfg_path = req
        .config_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.effective_h2n_config_dir());
    let filter_names: HashSet<String> = req
        .alias_names
        .into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let state_cl = state.clone();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<ImportH2nAliasesResponse> {
        let (_, entries, _) = scan_h2n3_aliases_dir(&cfg_path)?;
        let consolidated = consolidate_h2n_alias_entries(&entries);
        let mut pid_cache: HashMap<(u8, String), Option<u64>> = HashMap::new();
        let mut hands_cache: HashMap<u64, u64> = HashMap::new();

        let (has_summary_rows, allow_scan_fallback, batch_items, skipped, total_member_links) = {
            let db_guard = match active_opt {
                Some((_, ref db_arc)) => Some(
                    db_arc
                        .read()
                        .map_err(|_| ApiError::internal("db lock poisoned"))?,
                ),
                None => None,
            };
            let db_opt = db_guard.as_deref();
            let (has_summary_rows, allow_scan_fallback) = match db_opt {
                Some(db) => {
                    let cnt = db.count_player_summaries().unwrap_or(0);
                    (cnt > 0, cnt == 0 && db.fast_live_hand_count() <= 50_000)
                }
                None => (false, false),
            };
            if let Some(db) = db_opt {
                let mut pairs: Vec<(u8, String)> = Vec::new();
                for al in &consolidated {
                    let name = al.name.trim();
                    if name.is_empty()
                        || (!filter_names.is_empty()
                            && !filter_names.contains(&name.to_ascii_lowercase()))
                    {
                        continue;
                    }
                    for p in &al.players {
                        let room = h2n_room_id_to_room(p.room_id);
                        if room != Room::Unknown {
                            pairs.push((room as u8, p.nickname.clone()));
                        }
                    }
                }
                prewarm_alias_member_caches(
                    db,
                    &pairs,
                    &[],
                    has_summary_rows,
                    &mut pid_cache,
                    &mut hands_cache,
                )?;
            }

            let mut skipped = 0usize;
            let mut total_member_links = 0usize;
            let mut batch_items: Vec<(String, String, Option<String>)> = Vec::new();
            for al in &consolidated {
                let name = al.name.trim();
                if name.is_empty() {
                    skipped += 1;
                    continue;
                }
                if !filter_names.is_empty() && !filter_names.contains(&name.to_ascii_lowercase()) {
                    continue;
                }
                let mut seen_pids_in_alias = HashSet::new();
                let mut members = Vec::with_capacity(al.players.len());
                for p in &al.players {
                    let room = h2n_room_id_to_room(p.room_id);
                    let pid = if db_opt.is_some() && room != Room::Unknown {
                        let key = (room as u8, p.nickname.trim().to_ascii_lowercase());
                        pid_cache.get(&key).copied().flatten()
                    } else {
                        None
                    };
                    if let Some(p_id) = pid {
                        if !seen_pids_in_alias.insert(p_id) {
                            continue;
                        }
                    }
                    total_member_links += 1;
                    members.push(serde_json::json!({
                        "player_id": pid,
                        "room_id": room as u8,
                        "room": room.as_str(),
                        "name": p.nickname,
                        "player_name": p.nickname,
                        "h2n_room_name": p.room_name,
                        "min_timestamp_utc": null,
                        "max_timestamp_utc": null,
                    }));
                }
                let members_json = serde_json::to_string(&members)?;
                batch_items.push((name.to_string(), members_json, None));
            }
            (has_summary_rows, allow_scan_fallback, batch_items, skipped, total_member_links)
        };

        let saved_recs = if batch_items.is_empty() {
            Vec::new()
        } else {
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.upsert_aliases_batch(&batch_items)?
        };
        let imported = saved_recs.len();

        if imported > 0 {
            state_cl.invalidate_eval_caches_only();
        }
        let db_guard = match active_opt {
            Some((_, ref db_arc)) => Some(
                db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?,
            ),
            None => None,
        };
        let db_opt = db_guard.as_deref();
        let out_aliases: Vec<AliasDto> = saved_recs
            .into_iter()
            .map(|r| {
                alias_record_to_dto_cached(
                    db_opt,
                    r,
                    has_summary_rows,
                    allow_scan_fallback,
                    &mut pid_cache,
                    &mut hands_cache,
                )
            })
            .collect();

        Ok(ImportH2nAliasesResponse {
            imported,
            skipped,
            total_member_links,
            aliases: out_aliases,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub fn get_or_scan_h2n_catalog(
    state: &AppState,
    cfg_path: &PathBuf,
) -> ApiResult<Arc<pd_h2n::H2nConfigCatalog>> {
    let norm = cfg_path
        .canonicalize()
        .unwrap_or_else(|_| cfg_path.clone());
    if let Ok(cache) = state.h2n_cache.lock() {
        if let Some(cat) = cache.get(&norm) {
            return Ok(cat.clone());
        }
    }
    let scanned = Arc::new(scan_h2n3_config(&norm)?);
    state.cache_h2n_catalog(norm, scanned.clone());
    Ok(scanned)
}

// ============================================================================
// Cohorts CRUD (Explicit & Dynamic Rule Cohorts)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CohortConditionDto {
    pub stat_id: String,
    pub op: String,
    pub value: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CohortRuleDto {
    #[serde(default)]
    pub min_hands: u64,
    #[serde(default)]
    pub conditions: Vec<CohortConditionDto>,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CohortDto {
    pub cohort_id: i64,
    pub name: String,
    pub mode: String,
    pub rule: Option<CohortRuleDto>,
    pub membership_hash: String,
    pub member_count: usize,
    pub player_ids: Vec<u64>,
    pub folder: String,
    pub created_at: i64,
}

fn parse_cohort_rule(rule_json: &str) -> Option<CohortRuleDto> {
    if rule_json.trim().is_empty() || rule_json.trim() == "{}" {
        None
    } else {
        serde_json::from_str(rule_json).ok()
    }
}

fn cohort_record_to_dto(rec: CohortRecord) -> CohortDto {
    let player_ids: Vec<u64> = serde_json::from_str(&rec.members_json).unwrap_or_default();
    let rule = parse_cohort_rule(&rec.rule_json);
    CohortDto {
        cohort_id: rec.cohort_id,
        name: rec.name,
        mode: rec.mode,
        rule,
        membership_hash: rec.membership_hash,
        member_count: player_ids.len(),
        player_ids,
        folder: rec.folder,
        created_at: rec.created_at,
    }
}

fn cohort_summary_to_dto(rec: CohortSummaryRecord) -> CohortDto {
    let rule = parse_cohort_rule(&rec.rule_json);
    CohortDto {
        cohort_id: rec.cohort_id,
        name: rec.name,
        mode: rec.mode,
        rule,
        membership_hash: rec.membership_hash,
        member_count: rec.member_count,
        player_ids: Vec::new(),
        folder: rec.folder,
        created_at: rec.created_at,
    }
}

#[derive(Deserialize, Default)]
pub struct ListCohortsQuery {
    #[serde(default)]
    pub include_members: bool,
}

#[derive(Serialize)]
pub struct ListCohortsResponse {
    pub cohorts: Vec<CohortDto>,
    #[serde(default)]
    pub folders: Vec<String>,
}

pub async fn list_cohorts(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ListCohortsQuery>,
) -> ApiResult<Json<ListCohortsResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let include_members = q.include_members;
    let (cohorts, folders) = tokio::task::spawn_blocking(move || -> ApiResult<(Vec<CohortDto>, Vec<String>)> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let cohorts = if include_members {
            db.list_cohorts()?
                .into_iter()
                .map(cohort_record_to_dto)
                .collect()
        } else {
            db.list_cohort_summaries()?
                .into_iter()
                .map(cohort_summary_to_dto)
                .collect()
        };
        let folders = db.list_cohort_folders()?;
        Ok((cohorts, folders))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(ListCohortsResponse { cohorts, folders }))
}

#[derive(Deserialize)]
pub struct CreateCohortRequest {
    pub name: String,
    #[serde(default = "default_explicit_mode")]
    pub mode: String,
    #[serde(default)]
    pub player_ids: Vec<u64>,
    #[serde(default)]
    pub rule: Option<CohortRuleDto>,
    #[serde(default)]
    pub folder: Option<String>,
}

fn default_explicit_mode() -> String {
    "explicit".to_string()
}

fn eval_cmp(lhs: f64, op: &str, rhs: f64) -> bool {
    match op.trim() {
        ">=" => lhs >= rhs,
        ">" => lhs > rhs,
        "<=" => lhs <= rhs,
        "<" => lhs < rhs,
        "==" | "=" => (lhs - rhs).abs() <= 1e-9,
        "!=" => (lhs - rhs).abs() > 1e-9,
        _ => false,
    }
}

fn is_supported_cmp_op(op: &str) -> bool {
    matches!(op.trim(), ">=" | ">" | "<=" | "<" | "==" | "=" | "!=")
}

pub async fn create_cohort(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateCohortRequest>,
) -> ApiResult<Json<CohortDto>> {
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("cohort name cannot be empty"));
    }
    let mode = req.mode.trim().to_ascii_lowercase();
    if mode != "explicit" && mode != "dynamic" {
        return Err(ApiError::bad_request(
            "cohort mode must be 'explicit' or 'dynamic'",
        ));
    }

    let (_p, db_arc) = state.active_db()?;
    let registry = state.build_registry_with_custom_stats();
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = if mode == "dynamic" {
        Some(
            state
                .heavy_query_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("query semaphore closed"))?,
        )
    } else {
        None
    };
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("cohort creation cancelled by client"));
    }

    let dto = tokio::task::spawn_blocking(move || -> ApiResult<CohortDto> {
        let _permit = permit;
        let is_aborted = || client_cancelled.load(Ordering::Relaxed);
        if is_aborted() {
            return Err(ApiError::cancelled("cohort creation cancelled by client"));
        }
        let (mut player_ids, rule_json) = if mode == "dynamic" {
            let db = db_arc
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            let rule = req.rule.unwrap_or_default();
            let qf = build_query_filter(rule.filter.as_ref())?;
            // Validate referenced stat IDs upfront
            for cond in &rule.conditions {
                if registry.get(&cond.stat_id).is_none() {
                    return Err(ApiError::bad_request(format!(
                        "unknown stat_id '{}' in cohort rule",
                        cond.stat_id
                    )));
                }
                if !is_supported_cmp_op(&cond.op) {
                    return Err(ApiError::bad_request(format!(
                        "unsupported operator '{}' in cohort rule",
                        cond.op
                    )));
                }
            }
            let stat_ids: Vec<&str> = rule.conditions.iter().map(|c| c.stat_id.as_str()).collect();
            let mut matched = Vec::new();
            if stat_ids.is_empty() {
                if qf.is_unfiltered_for_summary() {
                    let quick = aggregate_all_player_quick_stats_cancellable(&db, &client_cancelled)?;
                    matched = quick
                        .iter()
                        .filter(|(_, st)| st.hands >= rule.min_hands)
                        .map(|(&pid, _)| pid)
                        .collect();
                } else {
                    let per_player = StatEngine::compute_per_player_cancellable(
                        &db,
                        &registry,
                        &qf,
                        &["HANDS"],
                        rule.min_hands,
                        None,
                        &is_aborted,
                    )?;
                    matched = per_player
                        .into_iter()
                        .filter_map(|(pid, res)| {
                            res.get("HANDS")
                                .is_some_and(|r| r.opps >= rule.min_hands)
                                .then_some(pid)
                        })
                        .collect();
                }
                matched.sort_unstable();
            } else {
                // Single-pass parallel per-player evaluation (eliminates O(P) full DB scans!)
                let per_player = StatEngine::compute_per_player_cancellable(
                    &db,
                    &registry,
                    &qf,
                    &stat_ids,
                    rule.min_hands,
                    None,
                    &is_aborted,
                )?;
                for (pid, res) in per_player {
                    let mut ok = true;
                    for cond in &rule.conditions {
                        let val_opt = res.get(&cond.stat_id).and_then(|r| r.value);
                        match val_opt {
                            Some(v) if eval_cmp(v, &cond.op, cond.value) => {}
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        matched.push(pid);
                    }
                }
                matched.sort_unstable();
            }
            (matched, serde_json::to_string(&rule)?)
        } else {
            let mut ids = req.player_ids;
            ids.sort_unstable();
            ids.dedup();
            (ids, "{}".to_string())
        };

        player_ids.sort_unstable();
        player_ids.dedup();
        let membership_hash = Database::compute_membership_hash(&player_ids);
        let members_json = serde_json::to_string(&player_ids)?;

        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;

        let folder_req = req.folder.clone();
        let rec = if let Some(existing) = db.get_cohort_by_name(&name)? {
            db.update_cohort_in_folder(
                existing.cohort_id,
                &name,
                &mode,
                &rule_json,
                &membership_hash,
                &members_json,
                folder_req.as_deref(),
            )?;
            db.get_cohort(existing.cohort_id)?
                .ok_or_else(|| ApiError::internal("cohort disappeared after update"))?
        } else {
            db.create_cohort_in_folder(
                &name,
                &mode,
                &rule_json,
                &membership_hash,
                &members_json,
                folder_req.as_deref().unwrap_or(""),
            )?
        };
        Ok(cohort_record_to_dto(rec))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(dto))
}

#[derive(Serialize)]
pub struct DeleteCohortResponse {
    pub deleted: bool,
    pub cohort_id: i64,
}

pub async fn delete_cohort(
    State(state): State<Arc<AppState>>,
    AxumPath(cohort_id): AxumPath<i64>,
) -> ApiResult<Json<DeleteCohortResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let deleted = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        Ok(db.delete_cohort(cohort_id)?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(DeleteCohortResponse { deleted, cohort_id }))
}

#[derive(Deserialize)]
pub struct BatchDeleteCohortsRequest {
    #[serde(default)]
    pub cohort_ids: Vec<i64>,
}

#[derive(Serialize)]
pub struct BatchDeleteCohortsResponse {
    pub deleted_count: usize,
    pub requested_count: usize,
}

pub async fn batch_delete_cohorts(
    State(state): State<Arc<AppState>>,
    Json(req): Json<BatchDeleteCohortsRequest>,
) -> ApiResult<Json<BatchDeleteCohortsResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let requested_count = req.cohort_ids.len();
    let ids = req.cohort_ids;
    let deleted_count = tokio::task::spawn_blocking(move || -> ApiResult<usize> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        Ok(db.delete_cohorts_batch(&ids)?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(BatchDeleteCohortsResponse {
        deleted_count,
        requested_count,
    }))
}

#[derive(Deserialize)]
pub struct BatchMoveCohortsFolderRequest {
    #[serde(default)]
    pub cohort_ids: Vec<i64>,
    #[serde(default)]
    pub folder: String,
}

pub async fn batch_move_cohorts_folder(
    State(state): State<Arc<AppState>>,
    Json(req): Json<BatchMoveCohortsFolderRequest>,
) -> ApiResult<Json<BatchMoveFolderResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let ids = req.cohort_ids;
    let folder = normalize_folder_path(&req.folder);
    let folder_cl = folder.clone();
    let (updated_count, folders) = tokio::task::spawn_blocking(move || -> ApiResult<(usize, Vec<String>)> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let updated = db.set_cohorts_folder_batch(&ids, &folder_cl)?;
        let folders = db.list_cohort_folders()?;
        Ok((updated, folders))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(BatchMoveFolderResponse {
        updated_count,
        folder,
        folders,
    }))
}

// ============================================================================
// Player / Alias / Cohort Results Graph (`POST /api/players/graph`)
// Chronological Net Won / All-in EV / Showdown / Non-Showdown / Rake curve
// ============================================================================

#[derive(Deserialize, Default)]
pub struct PlayerGraphRequest {
    #[serde(default)]
    pub subject: SubjectSpec,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub max_points: Option<usize>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PlayerGraphPointDto {
    pub hand_index: u64,
    pub timestamp_utc: i64,
    pub net_bb: f64,
    pub ev_bb: f64,
    pub sd_bb: f64,
    pub nsd_bb: f64,
    pub net_cash: f64,
    pub ev_cash: f64,
    pub sd_cash: f64,
    pub nsd_cash: f64,
    pub net_chips: f64,
    pub ev_chips: f64,
    pub sd_chips: f64,
    pub nsd_chips: f64,
}

#[derive(Serialize)]
pub struct PlayerGraphResponse {
    pub subject_label: String,
    pub subject_kind: String,
    pub total_hands: u64,
    /// Total seat participations (`== total_hands` for single player, `~5-6x total_hands` for pool).
    pub seat_hands: u64,
    pub tournaments_count: u64,
    pub currency_symbol: String,
    pub eval_ms: f64,
    pub net_bb: f64,
    pub ev_bb: f64,
    pub sd_bb: f64,
    pub nsd_bb: f64,
    pub rake_bb: f64,
    pub splash_bb: f64,
    pub fees_bb: f64,
    pub net_cash: f64,
    pub ev_cash: f64,
    pub sd_cash: f64,
    pub nsd_cash: f64,
    pub rake_cash: f64,
    pub splash_cash: f64,
    pub fees_cash: f64,
    pub net_chips: f64,
    pub ev_chips: f64,
    pub sd_chips: f64,
    pub nsd_chips: f64,
    pub bb_per_100: Option<f64>,
    pub ev_bb_per_100: Option<f64>,
    pub sd_bb_per_100: Option<f64>,
    pub nsd_bb_per_100: Option<f64>,
    pub chips_per_100: Option<f64>,
    pub ev_chips_per_100: Option<f64>,
    pub sd_chips_per_100: Option<f64>,
    pub nsd_chips_per_100: Option<f64>,
    pub cev_per_game: Option<f64>,
    pub net_chips_per_game: Option<f64>,
    pub points: Vec<PlayerGraphPointDto>,
}

fn graph_currency_symbol(c: Currency) -> &'static str {
    match c {
        Currency::Usd => "$",
        Currency::Eur => "€",
        Currency::Gbp => "£",
        Currency::Usdt => "₮",
        Currency::Cny => "¥",
        Currency::Cad => "C$",
        Currency::Brl => "R$",
        Currency::Rub => "₽",
        Currency::Chips | Currency::Other => "",
    }
}

mod graph_merge;

/// Fast non-cryptographic Fx hasher for high-cardinality `(room_id, tournament_hash)` sets
/// in `player_graph` (zero external crate dependency).
#[derive(Default)]
struct FxGraphHasher(u64);

impl std::hash::Hasher for FxGraphHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ (b as u64)).wrapping_mul(0x517cc1b727220a95);
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517cc1b727220a95);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517cc1b727220a95);
    }
}

type FxGraphSet<T> = HashSet<T, std::hash::BuildHasherDefault<FxGraphHasher>>;

pub async fn player_graph(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PlayerGraphRequest>,
) -> ApiResult<Json<PlayerGraphResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let max_points = req.max_points.unwrap_or(450).clamp(50, 1500);
    let subject_kind = match &req.subject {
        SubjectSpec::All => "all",
        SubjectSpec::Player { .. } => "player",
        SubjectSpec::Alias { .. } => "alias",
        SubjectSpec::Cohort { .. } => "cohort",
        SubjectSpec::Room { .. } => "room",
    }
    .to_string();

    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("player graph cancelled by client"));
    }

    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<PlayerGraphResponse> {
        let _permit = permit;
        if client_cancelled.load(Ordering::Relaxed) {
            return Err(ApiError::cancelled("player graph cancelled by client"));
        }
        let t0 = Instant::now();
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let (subject, subject_label) = resolve_subject_global(&state_cl, &db, &req.subject)?;
        let qf = build_query_filter(req.filter.as_ref())?;

        let scale = UNIT_SCALE as f64;
        let compiled_qf = qf.compile(&subject);
        let need_dec_stacks = !compiled_qf.decision_stack_filters.is_empty();
        let is_pool_mode = matches!(&subject, Subject::AllPlayers | Subject::RoomFilter(_));
        let apply_overlays = compiled_qf.only_with_hole_cards && db.has_overlays();
        let overlays = db.card_overlay_view();

        if is_pool_mode {
            // Bounded-RAM parallel streaming pool graph (100M+ hand safe!):
            // Precompiles filter ONCE, uses O(S) header fast-path + exact `matches_hand_header`,
            // applies card overlays, attributes per-seat rake/splash when seat-filtered, merges
            // overlapping chronological segment clusters, and uses adaptive min/max decimation so
            // finely-filtered pools NEVER collapse to 1–2 points!
            let tombstoned = db.tombstoned_uploads();
            let has_tombstones = !tombstoned.is_empty();

            // Chronologically order segments by `min_timestamp_utc`
            let mut seg_order: Vec<usize> = (0..db.segments().len()).collect();
            seg_order.sort_by_key(|&i| {
                let h = db.segments()[i].header();
                (h.min_timestamp_utc, h.segment_id)
            });

            let has_fine_filter = compiled_qf.pos_mask != 0
                || compiled_qf.br_stage_mask != 0
                || compiled_qf.exclude_walks
                || compiled_qf.only_with_hole_cards
                || compiled_qf.board_texture_all != 0
                || compiled_qf.board_texture_any != 0
                || compiled_qf.board_texture_none != 0
                || compiled_qf.hand_flags_all != 0
                || compiled_qf.hand_flags_none != 0
                || compiled_qf.has_any_stack_filter
                || compiled_qf.has_level_filter
                || compiled_qf.min_buyin_cents.is_some()
                || compiled_qf.max_buyin_cents.is_some()
                || compiled_qf.only_unknown_buyin
                || compiled_qf.min_table_max.is_some()
                || compiled_qf.max_table_max.is_some()
                || compiled_qf.min_players.is_some()
                || compiled_qf.max_players.is_some();

            // Pass 1: count matching hands via O(1) segment-header fast-path (or exact `matches_hand_header` fallback)
            let mut total_matching_hands: u64 = 0;
            if !has_fine_filter {
                for &si in &seg_order {
                    if client_cancelled.load(Ordering::Relaxed) {
                        return Err(ApiError::cancelled("player graph cancelled by client"));
                    }
                    let seg = &db.segments()[si];
                    let hdr = seg.header();
                    if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                        continue;
                    }
                    if !compiled_qf.segment_may_match(hdr) {
                        continue;
                    }
                    let seg_all_match = (!has_tombstones || hdr.upload_id != 0)
                        && (compiled_qf.room_mask == 0
                            || (hdr.room_mask & !compiled_qf.room_mask) == 0)
                        && (compiled_qf.game_mask == 0
                            || (hdr.game_mask & !compiled_qf.game_mask) == 0)
                        && (compiled_qf.format_mask == 0
                            || (hdr.format_mask & !compiled_qf.format_mask) == 0)
                        && compiled_qf
                            .min_timestamp_utc
                            .is_none_or(|lo| hdr.min_timestamp_utc >= lo)
                        && compiled_qf
                            .max_timestamp_utc
                            .is_none_or(|hi| hdr.max_timestamp_utc <= hi)
                        && compiled_qf
                            .min_bb_units
                            .is_none_or(|lo| hdr.min_bb_units >= lo)
                        && compiled_qf
                            .max_bb_units
                            .is_none_or(|hi| hdr.max_bb_units <= hi);
                    if seg_all_match {
                        total_matching_hands += hdr.n_hands;
                        continue;
                    }
                    for (hi, h) in seg.hands().iter().enumerate() {
                        if (hi & 1023) == 0 && client_cancelled.load(Ordering::Relaxed) {
                            return Err(ApiError::cancelled("player graph cancelled by client"));
                        }
                        if has_tombstones && tombstoned.contains(&h.upload_id) {
                            continue;
                        }
                        if compiled_qf.matches_hand_header(h) {
                            total_matching_hands += 1;
                        }
                    }
                }
            }

            let target_buckets = (max_points / 2).max(20) as u64;
            let mut emit_every: u64 = if has_fine_filter {
                1
            } else {
                (total_matching_hands / target_buckets).max(1)
            };

            let mut currency_counts: [u64; 16] = [0; 16];
            let mut total_hands: u64 = 0;
            let mut seat_hands: u64 = 0;
            let mut distinct_tournaments: FxGraphSet<(u8, u64)> = FxGraphSet::default();
            let mut cum_net_bb = 0.0f64;
            let mut cum_ev_bb = 0.0f64;
            let mut cum_sd_bb = 0.0f64;
            let mut cum_nsd_bb = 0.0f64;
            let mut cum_rake_bb = 0.0f64;
            let mut cum_splash_bb = 0.0f64;
            let mut cum_net_cash = 0.0f64;
            let mut cum_ev_cash = 0.0f64;
            let mut cum_sd_cash = 0.0f64;
            let mut cum_nsd_cash = 0.0f64;
            let mut cum_rake_cash = 0.0f64;
            let mut cum_splash_cash = 0.0f64;
            let mut chips_hands = 0u64;
            let mut cum_net_chips = 0.0f64;
            let mut cum_ev_chips = 0.0f64;
            let mut cum_sd_chips = 0.0f64;
            let mut cum_nsd_chips = 0.0f64;

            let mut points: Vec<PlayerGraphPointDto> = Vec::with_capacity(max_points + 4);
            let mut first_ts_set = false;
            let mut last_ts: i64 = 0;
            let mut bucket_min: Option<PlayerGraphPointDto> = None;
            let mut bucket_max: Option<PlayerGraphPointDto> = None;
            let mut in_bucket: u64 = 0;

            // Compact 40B integer per-hand accumulator (half the cache footprint of float fields;
            // converts `i64` units -> `f64` bb/cash ONCE per hand instead of per seat).
            #[derive(Default, Clone, Copy)]
            struct HandAgg {
                net_units: i64,
                ev_units: i64,
                sd_units: i64,
                rake_units: i64,
                seats: u32,
            }

            #[repr(C)]
            #[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
            struct OrderedHandDelta {
                ts: i64,
                uid: u64,
                tournament_hash: u64,
                seats: u32,
                room_id: u8,
                is_tourney: u8,
                currency: u8,
                _pad: u8,
                net_bb: f64,
                ev_bb: f64,
                sd_bb: f64,
                nsd_bb: f64,
                rake_bb: f64,
                splash_bb: f64,
                net_cash: f64,
                ev_cash: f64,
                sd_cash: f64,
                nsd_cash: f64,
                rake_cash: f64,
                splash_cash: f64,
            }

            // Shared bounded thread pool for parallel Zstd decompression & segment aggregation (keeps CPU <= 70%).
            static GRAPH_POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
            let graph_pool = GRAPH_POOL.get_or_init(|| {
                let threads = std::thread::available_parallelism()
                    .map(|n| ((n.get() * 2) / 3).clamp(4, 16))
                    .unwrap_or(4);
                rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .stack_size(8 * 1024 * 1024)
                    .build()
                    .expect("failed to build graph rayon pool")
            });

            let segments = db.segments();
            let active_seg_indices: Vec<usize> = seg_order
                .into_iter()
                .filter(|&si| {
                    let hdr = segments[si].header();
                    if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                        return false;
                    }
                    compiled_qf.segment_may_match(hdr) && !segments[si].hands().is_empty()
                })
                .collect();

            // Only a strict timestamp gap permits concatenation. Overlap
            // (including a shared boundary) requires one chronological merge.
            let mut clusters: Vec<Vec<usize>> = Vec::new();
            let mut cur_cluster: Vec<usize> = Vec::new();
            let mut cur_max_ts = i64::MIN;
            for &si in &active_seg_indices {
                let hdr = segments[si].header();
                if !cur_cluster.is_empty() && hdr.min_timestamp_utc > cur_max_ts {
                    clusters.push(std::mem::take(&mut cur_cluster));
                }
                cur_cluster.push(si);
                cur_max_ts = cur_max_ts.max(hdr.max_timestamp_utc);
            }
            if !cur_cluster.is_empty() {
                clusters.push(cur_cluster);
            }

            let compact_adaptive_points = |pts: &mut Vec<PlayerGraphPointDto>| {
                if pts.len() <= 4 {
                    return;
                }
                let mut next = Vec::with_capacity(pts.len() / 2 + 2);
                next.push(pts[0].clone());
                let mut idx = 1usize;
                while idx < pts.len() {
                    let end = (idx + 4).min(pts.len());
                    let slice = &pts[idx..end];
                    let (mut mn_i, mut mx_i) = (0usize, 0usize);
                    for (j, p) in slice.iter().enumerate().skip(1) {
                        if p.net_bb < slice[mn_i].net_bb {
                            mn_i = j;
                        }
                        if p.net_bb > slice[mx_i].net_bb {
                            mx_i = j;
                        }
                    }
                    if mn_i == mx_i {
                        next.push(slice[mn_i].clone());
                    } else if mn_i < mx_i {
                        next.push(slice[mn_i].clone());
                        next.push(slice[mx_i].clone());
                    } else {
                        next.push(slice[mx_i].clone());
                        next.push(slice[mn_i].clone());
                    }
                    idx = end;
                }
                *pts = next;
            };

            let mut push_delta = |d: &OrderedHandDelta| {
                if !first_ts_set {
                    first_ts_set = true;
                    points.push(PlayerGraphPointDto {
                        hand_index: 0,
                        timestamp_utc: d.ts,
                        net_bb: 0.0,
                        ev_bb: 0.0,
                        sd_bb: 0.0,
                        nsd_bb: 0.0,
                        net_cash: 0.0,
                        ev_cash: 0.0,
                        sd_cash: 0.0,
                        nsd_cash: 0.0,
                        net_chips: 0.0,
                        ev_chips: 0.0,
                        sd_chips: 0.0,
                        nsd_chips: 0.0,
                    });
                }
                last_ts = d.ts;
                if d.tournament_hash != 0 {
                    distinct_tournaments.insert((d.room_id, d.tournament_hash));
                }
                currency_counts[(d.currency as usize).min(15)] += 1;
                total_hands += 1;
                seat_hands += d.seats as u64;
                cum_net_bb += d.net_bb;
                cum_ev_bb += d.ev_bb;
                cum_sd_bb += d.sd_bb;
                cum_nsd_bb += d.nsd_bb;
                cum_rake_bb += d.rake_bb;
                cum_splash_bb += d.splash_bb;
                cum_net_cash += d.net_cash;
                cum_ev_cash += d.ev_cash;
                cum_sd_cash += d.sd_cash;
                cum_nsd_cash += d.nsd_cash;
                cum_rake_cash += d.rake_cash;
                cum_splash_cash += d.splash_cash;
                if d.is_tourney != 0 {
                    chips_hands += 1;
                    cum_net_chips += d.net_cash;
                    cum_ev_chips += d.ev_cash;
                    cum_sd_chips += d.sd_cash;
                    cum_nsd_chips += d.nsd_cash;
                }

                let pt = PlayerGraphPointDto {
                    hand_index: total_hands,
                    timestamp_utc: d.ts,
                    net_bb: cum_net_bb,
                    ev_bb: cum_ev_bb,
                    sd_bb: cum_sd_bb,
                    nsd_bb: cum_nsd_bb,
                    net_cash: cum_net_cash,
                    ev_cash: cum_ev_cash,
                    sd_cash: cum_sd_cash,
                    nsd_cash: cum_nsd_cash,
                    net_chips: cum_net_chips,
                    ev_chips: cum_ev_chips,
                    sd_chips: cum_sd_chips,
                    nsd_chips: cum_nsd_chips,
                };

                if emit_every == 1 {
                    points.push(pt);
                    if has_fine_filter && points.len() > max_points * 2 {
                        compact_adaptive_points(&mut points);
                        emit_every = emit_every.saturating_mul(2).max(2);
                    }
                } else {
                    if bucket_min.as_ref().is_none_or(|m| pt.net_bb < m.net_bb) {
                        bucket_min = Some(pt.clone());
                    }
                    if bucket_max.as_ref().is_none_or(|m| pt.net_bb > m.net_bb) {
                        bucket_max = Some(pt);
                    }
                    in_bucket += 1;
                    if in_bucket >= emit_every {
                        if let (Some(mn), Some(mx)) = (bucket_min.take(), bucket_max.take()) {
                            if mn.hand_index == mx.hand_index {
                                points.push(mn);
                            } else if mn.hand_index < mx.hand_index {
                                points.push(mn);
                                points.push(mx);
                            } else {
                                points.push(mx);
                                points.push(mn);
                            }
                        }
                        in_bucket = 0;
                        if has_fine_filter && points.len() > max_points * 2 {
                            compact_adaptive_points(&mut points);
                            emit_every = emit_every.saturating_mul(2);
                        }
                    }
                }
            };

            let eval_segment_deltas = |si: usize| -> ApiResult<Vec<OrderedHandDelta>> {
                if client_cancelled.load(Ordering::Relaxed) {
                    return Err(ApiError::cancelled("player graph cancelled by client"));
                }
                let seg = &segments[si];
                let hands = seg.hands();
                let mut aggs = vec![HandAgg::default(); hands.len()];
                let inv_scale = 1.0 / scale;
                let mut accum_rec = |_hand: &pd_model::HandRec, rec: &pd_model::PlayerHandRec| {
                    let is_sd = (rec.preflop_flags & pf_flags::WENT_TO_SD) != 0;
                    let a = &mut aggs[rec.hand_local_idx as usize];
                    a.seats += 1;
                    a.rake_units += rec.rake_units.max(0);
                    a.net_units += rec.net_units;
                    a.ev_units += rec.ev_net_units;
                    if is_sd {
                        a.sd_units += rec.net_units;
                    }
                };
                let hot_opt = if !apply_overlays {
                    seg.hand_seats_hot()
                } else {
                    None
                };
                if let Some(hot) = hot_opt {
                    let upload_ids_col = hot.upload_ids_col();
                    let preflop_flags = hot.preflop_flags();
                    let fin = hot.fin();
                    if !need_dec_stacks && !has_fine_filter {
                        for (hidx, hand) in hands.iter().enumerate() {
                            if (hidx & 4095) == 0 && client_cancelled.load(Ordering::Relaxed) {
                                return Err(ApiError::cancelled("player graph cancelled by client"));
                            }
                            if has_tombstones
                                && upload_ids_col.is_none()
                                && tombstoned.contains(&hand.upload_id)
                            {
                                continue;
                            }
                            if !compiled_qf.matches_hand_header(hand) {
                                continue;
                            }
                            let a = &mut aggs[hidx];
                            for slot in hot.hand_seat_range(hidx) {
                                if has_tombstones
                                    && upload_ids_col
                                        .is_some_and(|col| tombstoned.contains(&col[slot]))
                                {
                                    continue;
                                }
                                let f = fin[slot];
                                a.seats += 1;
                                a.rake_units += hot.rake_units(slot).max(0);
                                a.net_units += f.net_units;
                                a.ev_units += f.ev_net_units;
                                if (preflop_flags[slot] & pf_flags::WENT_TO_SD) != 0 {
                                    a.sd_units += f.net_units;
                                }
                            }
                        }
                    } else {
                        let mut ev_cursor = if need_dec_stacks {
                            Some(pd_storage::EventSuperchunkCursor::new(seg))
                        } else {
                            None
                        };
                        let last_ev_blk = seg.event_block_count().saturating_sub(1);
                        for (hidx, hand) in hands.iter().enumerate() {
                            if (hidx & 4095) == 0 && client_cancelled.load(Ordering::Relaxed) {
                                return Err(ApiError::cancelled("player graph cancelled by client"));
                            }
                            if has_tombstones
                                && upload_ids_col.is_none()
                                && tombstoned.contains(&hand.upload_id)
                            {
                                continue;
                            }
                            if !compiled_qf.matches_hand_header(hand) {
                                continue;
                            }
                            for slot in hot.hand_seat_range(hidx) {
                                if has_tombstones
                                    && upload_ids_col
                                        .is_some_and(|col| tombstoned.contains(&col[slot]))
                                {
                                    continue;
                                }
                                let rec = hot.reconstruct_player_hand_rec(hidx as u32, slot, hand);
                                if !compiled_qf.matches_hand(hand, &rec) {
                                    continue;
                                }
                                if let Some(ref mut cur) = ev_cursor {
                                    let events = cur.hand_events_bounded(
                                        hidx as u32,
                                        last_ev_blk,
                                        Some(&client_cancelled),
                                    )?;
                                    if !pd_stats::hand_matches_decision_stacks(
                                        hand,
                                        &rec,
                                        events,
                                        &compiled_qf,
                                    ) {
                                        continue;
                                    }
                                }
                                accum_rec(hand, &rec);
                            }
                        }
                    }
                } else {
                    let mut blk_buf: Vec<pd_model::PlayerHandRec> = Vec::new();
                    let mut comp_buf: Vec<u8> = Vec::new();
                    if need_dec_stacks {
                        let mut pending: Vec<pd_model::PlayerHandRec> = Vec::new();
                        seg.for_each_player_block_bulk_cancellable(
                            Some(&client_cancelled),
                            &mut blk_buf,
                            &mut comp_buf,
                            |blk| {
                                for raw_rec in blk {
                                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                        continue;
                                    }
                                    let hidx = raw_rec.hand_local_idx as usize;
                                    let Some(hand) = hands.get(hidx) else {
                                        continue;
                                    };
                                    let mut rec = *raw_rec;
                                    if apply_overlays {
                                        overlays.apply(&mut rec);
                                    }
                                    if compiled_qf.matches_hand(hand, &rec) {
                                        pending.push(rec);
                                    }
                                }
                            },
                        )?;
                        pending.sort_unstable_by_key(|r| r.hand_local_idx);
                        let last_ev_blk = pending
                            .last()
                            .map(|r| seg.event_block_for_hand_idx(r.hand_local_idx))
                            .unwrap_or(0);
                        let mut ev_cursor = pd_storage::EventSuperchunkCursor::new(seg);
                        for (pi, rec) in pending.into_iter().enumerate() {
                            if (pi & 255) == 0 && client_cancelled.load(Ordering::Relaxed) {
                                return Err(ApiError::cancelled("player graph cancelled by client"));
                            }
                            let hand = &hands[rec.hand_local_idx as usize];
                            let events = ev_cursor.hand_events_bounded(
                                rec.hand_local_idx,
                                last_ev_blk,
                                Some(&client_cancelled),
                            )?;
                            if pd_stats::hand_matches_decision_stacks(
                                hand,
                                &rec,
                                events,
                                &compiled_qf,
                            ) {
                                accum_rec(hand, &rec);
                            }
                        }
                    } else {
                        seg.for_each_player_block_bulk_cancellable(
                            Some(&client_cancelled),
                            &mut blk_buf,
                            &mut comp_buf,
                            |blk| {
                                for raw_rec in blk {
                                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                        continue;
                                    }
                                    let hidx = raw_rec.hand_local_idx as usize;
                                    let Some(hand) = hands.get(hidx) else {
                                        continue;
                                    };
                                    let mut rec = *raw_rec;
                                    if apply_overlays {
                                        overlays.apply(&mut rec);
                                    }
                                    if compiled_qf.matches_hand(hand, &rec) {
                                        accum_rec(hand, &rec);
                                    }
                                }
                            },
                        )?;
                    }
                }
                let mut order: Vec<usize> = aggs
                    .iter()
                    .enumerate()
                    .filter_map(|(i, a)| if a.seats > 0 { Some(i) } else { None })
                    .collect();
                let already_sorted = order.windows(2).all(|w| {
                    let a = &hands[w[0]];
                    let b = &hands[w[1]];
                    (a.timestamp_utc, a.hand_uid) <= (b.timestamp_utc, b.hand_uid)
                });
                if !already_sorted {
                    order.sort_unstable_by_key(|&i| (hands[i].timestamp_utc, hands[i].hand_uid));
                }

                let th_slice = seg.tournament_hashes_slice();
                let mut deltas = Vec::with_capacity(order.len());
                for hidx in order {
                    let h = &hands[hidx];
                    let a = aggs[hidx];
                    let inv_bb = 1.0 / (h.bb_units.max(1) as f64);
                    let table_rake = h.rake_units.max(0) as f64;
                    let table_net_splash = ((-h.splash_units) - (-h.rake_units).max(0)) as f64;
                    let full_table = a.seats >= h.n_players.max(1) as u32;
                    let (rake_u, splash_u) = if full_table {
                        (table_rake, table_net_splash)
                    } else {
                        let r_u = a.rake_units as f64;
                        let s_u = if table_net_splash != 0.0 {
                            if h.rake_units > 0 {
                                table_net_splash * (r_u / (h.rake_units as f64))
                            } else {
                                table_net_splash * (a.seats as f64 / (h.n_players.max(1) as f64))
                            }
                        } else {
                            0.0
                        };
                        (r_u, s_u)
                    };
                    let rake_bb = rake_u * inv_bb;
                    let rake_cash = rake_u * inv_scale;
                    let splash_bb = splash_u * inv_bb;
                    let splash_cash = splash_u * inv_scale;
                    let nsd_units = a.net_units - a.sd_units;
                    let tournament_hash = th_slice
                        .and_then(|s| s.get(hidx).copied())
                        .unwrap_or(0);
                    deltas.push(OrderedHandDelta {
                        ts: h.timestamp_utc,
                        uid: h.hand_uid,
                        room_id: h.room_id,
                        tournament_hash,
                        is_tourney: u8::from(
                            tournament_hash != 0 || pd_model::GameFormat::from_u8(h.format).is_tournament(),
                        ),
                        _pad: 0,
                        currency: h.currency,
                        seats: a.seats,
                        net_bb: (a.net_units as f64) * inv_bb,
                        ev_bb: (a.ev_units as f64) * inv_bb,
                        sd_bb: (a.sd_units as f64) * inv_bb,
                        nsd_bb: (nsd_units as f64) * inv_bb,
                        rake_bb,
                        splash_bb,
                        net_cash: (a.net_units as f64) * inv_scale,
                        ev_cash: (a.ev_units as f64) * inv_scale,
                        sd_cash: (a.sd_units as f64) * inv_scale,
                        nsd_cash: (nsd_units as f64) * inv_scale,
                        rake_cash,
                        splash_cash,
                    });
                }
                Ok(deltas)
            };

            // Execute disjoint singleton runs in parallel; merge-sort overlapping clusters chronologically!
            let graph_spool_dir = if !db.is_read_only() && clusters.iter().any(|c| c.len() > 1) {
                let d = db.path().join(".tmp_graph");
                if std::fs::create_dir_all(&d).is_ok() {
                    Some(d)
                } else {
                    None
                }
            } else {
                None
            };
            let singleton_chunk = graph_pool.current_num_threads().max(8);
            let mut idx = 0usize;
            while idx < clusters.len() {
                if client_cancelled.load(Ordering::Relaxed) {
                    if let Some(ref d) = graph_spool_dir {
                        let _ = std::fs::remove_dir(d);
                    }
                    return Err(ApiError::cancelled("player graph cancelled by client"));
                }
                if clusters[idx].len() == 1 {
                    let mut run = Vec::with_capacity(singleton_chunk);
                    while idx < clusters.len() && clusters[idx].len() == 1 && run.len() < singleton_chunk {
                        run.push(clusters[idx][0]);
                        idx += 1;
                    }
                    let chunk_results: Vec<ApiResult<Vec<OrderedHandDelta>>> = graph_pool
                        .install(|| run.par_iter().map(|&si| eval_segment_deltas(si)).collect());
                    for seg_res in chunk_results {
                        let seg_res = match seg_res {
                            Ok(v) => v,
                            Err(e) => {
                                if let Some(ref d) = graph_spool_dir {
                                    let _ = std::fs::remove_dir(d);
                                }
                                return Err(e);
                            }
                        };
                        for block in seg_res.chunks(1024) {
                            if client_cancelled.load(Ordering::Relaxed) {
                                if let Some(ref d) = graph_spool_dir {
                                    let _ = std::fs::remove_dir(d);
                                }
                                return Err(ApiError::cancelled("player graph cancelled by client"));
                            }
                            for d in block {
                                push_delta(d);
                            }
                        }
                    }
                } else {
                    let cluster = &clusters[idx];
                    idx += 1;
                    // Bounded RAM budget: 1.2M × 128B OrderedHandDelta ≈ 153 MB (+ <=16 MB fan-in refill
                    // via MAX_MERGE_FANIN = 128 -> <=170 MB worst-case even on 500M-hand DBs) while
                    // merging <=1M overlapping DBs completely in memory without SpooledTempFile Zstd!
                    if let Err(e) = graph_merge::merge_cluster(
                        cluster,
                        |si| segments[si].header().n_hands,
                        1_200_000,
                        graph_spool_dir.as_deref(),
                        |batch| {
                            graph_pool.install(|| {
                                batch.par_iter().map(|&si| eval_segment_deltas(si)).collect()
                            })
                        },
                        |d| (d.ts, d.uid),
                        &mut push_delta,
                        &client_cancelled,
                    ) {
                        if let Some(ref d) = graph_spool_dir {
                            let _ = std::fs::remove_dir(d);
                        }
                        return Err(e);
                    }
                }
            }
            if let Some(ref d) = graph_spool_dir {
                let _ = std::fs::remove_dir(d);
            }

            if emit_every > 1 && total_hands > 0 {
                if let (Some(mn), Some(mx)) = (bucket_min.take(), bucket_max.take()) {
                    if mn.hand_index == mx.hand_index {
                        points.push(mn);
                    } else if mn.hand_index < mx.hand_index {
                        points.push(mn);
                        points.push(mx);
                    } else {
                        points.push(mx);
                        points.push(mn);
                    }
                }
                let final_pt = PlayerGraphPointDto {
                    hand_index: total_hands,
                    timestamp_utc: last_ts,
                    net_bb: cum_net_bb,
                    ev_bb: cum_ev_bb,
                    sd_bb: cum_sd_bb,
                    nsd_bb: cum_nsd_bb,
                    net_cash: cum_net_cash,
                    ev_cash: cum_ev_cash,
                    sd_cash: cum_sd_cash,
                    nsd_cash: cum_nsd_cash,
                    net_chips: cum_net_chips,
                    ev_chips: cum_ev_chips,
                    sd_chips: cum_sd_chips,
                    nsd_chips: cum_nsd_chips,
                };
                if points.last().is_none_or(|p| p.hand_index != final_pt.hand_index) {
                    points.push(final_pt);
                }
            }

            if chips_hands == 0 && distinct_tournaments.is_empty() {
                chips_hands = total_hands;
                cum_net_chips = cum_net_cash;
                cum_ev_chips = cum_ev_cash;
                cum_sd_chips = cum_sd_cash;
                cum_nsd_chips = cum_nsd_cash;
                for p in points.iter_mut() {
                    p.net_chips = p.net_cash;
                    p.ev_chips = p.ev_cash;
                    p.sd_chips = p.sd_cash;
                    p.nsd_chips = p.nsd_cash;
                }
            }

            let dominant_currency = currency_counts
                .iter()
                .enumerate()
                .max_by_key(|(_, c)| **c)
                .map(|(idx, _)| Currency::from_u8(idx as u8))
                .unwrap_or(Currency::Usd);
            let currency_symbol = graph_currency_symbol(dominant_currency).to_string();
            let fees_bb = cum_rake_bb + cum_splash_bb;
            let fees_cash = cum_rake_cash + cum_splash_cash;
            let rate = |v: f64| {
                if total_hands > 0 {
                    Some((v / (total_hands as f64)) * 100.0)
                } else {
                    None
                }
            };
            let chips_rate = |v: f64| {
                if chips_hands > 0 {
                    Some((v / (chips_hands as f64)) * 100.0)
                } else {
                    None
                }
            };

            return Ok(PlayerGraphResponse {
                subject_label,
                subject_kind,
                total_hands,
                seat_hands,
                tournaments_count: distinct_tournaments.len() as u64,
                currency_symbol,
                eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
                net_bb: cum_net_bb,
                ev_bb: cum_ev_bb,
                sd_bb: cum_sd_bb,
                nsd_bb: cum_nsd_bb,
                rake_bb: cum_rake_bb,
                splash_bb: cum_splash_bb,
                fees_bb,
                net_cash: cum_net_cash,
                ev_cash: cum_ev_cash,
                sd_cash: cum_sd_cash,
                nsd_cash: cum_nsd_cash,
                rake_cash: cum_rake_cash,
                splash_cash: cum_splash_cash,
                fees_cash,
                net_chips: cum_net_chips,
                ev_chips: cum_ev_chips,
                sd_chips: cum_sd_chips,
                nsd_chips: cum_nsd_chips,
                bb_per_100: rate(cum_net_bb),
                ev_bb_per_100: rate(cum_ev_bb),
                sd_bb_per_100: rate(cum_sd_bb),
                nsd_bb_per_100: rate(cum_nsd_bb),
                chips_per_100: chips_rate(cum_net_chips),
                ev_chips_per_100: chips_rate(cum_ev_chips),
                sd_chips_per_100: chips_rate(cum_sd_chips),
                nsd_chips_per_100: chips_rate(cum_nsd_chips),
                cev_per_game: None,
                net_chips_per_game: None,
                points,
            });
        }

        // Single-player / Alias / Cohort chronological graph (parallel across segments, CSR up to 2,048 members!)
        struct RawPt {
            ts: i64,
            uid: u64,
            net_bb: f64,
            ev_bb: f64,
            rake_bb: f64,
            splash_bb: f64,
            net_cash: f64,
            ev_cash: f64,
            rake_cash: f64,
            splash_cash: f64,
            is_sd: bool,
            is_tourney: bool,
            seat_idx: u8,
        }

        let alias_map: Option<HashMap<u64, Vec<(Option<i64>, Option<i64>)>>> = match &subject {
            Subject::Alias { members, .. } => {
                let mut m: HashMap<u64, Vec<(Option<i64>, Option<i64>)>> = HashMap::new();
                for mem in members {
                    m.entry(mem.player_id)
                        .or_default()
                        .push((mem.min_timestamp_utc, mem.max_timestamp_utc));
                }
                Some(m)
            }
            _ => None,
        };
        let cohort_set: Option<HashSet<u64>> = match &subject {
            Subject::Cohort { player_ids, .. } => Some(player_ids.iter().copied().collect()),
            _ => None,
        };

        let explicit_members: Vec<(u64, Option<i64>, Option<i64>)> = match &subject {
            Subject::SinglePlayer(pid) => vec![(*pid, None, None)],
            Subject::Alias { members, .. } => members
                .iter()
                .map(|m| (m.player_id, m.min_timestamp_utc, m.max_timestamp_utc))
                .collect(),
            Subject::Cohort { .. } => cohort_set
                .as_ref()
                .map(|s| s.iter().map(|&pid| (pid, None, None)).collect())
                .unwrap_or_default(),
            Subject::AllPlayers | Subject::RoomFilter(_) => Vec::new(),
        };
        let use_csr = !explicit_members.is_empty() && explicit_members.len() <= 2_048;

        let tombstoned = db.tombstoned_uploads();
        let has_tombstones = !tombstoned.is_empty();

        static PLAYER_GRAPH_POOL: std::sync::OnceLock<rayon::ThreadPool> =
            std::sync::OnceLock::new();
        let pg_pool = PLAYER_GRAPH_POOL.get_or_init(|| {
            let threads = std::thread::available_parallelism()
                .map(|n| ((n.get() * 2) / 3).clamp(4, 16))
                .unwrap_or(4);
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .stack_size(8 * 1024 * 1024)
                .build()
                .expect("failed to build player graph rayon pool")
        });

        let candidate_segs: Vec<(&pd_storage::SegmentReader, Vec<(u64, Option<i64>, Option<i64>)>)> =
            db.segments()
                .iter()
                .filter_map(|seg| {
                    let hdr = seg.header();
                    if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                        return None;
                    }
                    if !compiled_qf.segment_may_match(hdr) {
                        return None;
                    }
                    if use_csr {
                        let mut seg_members = Vec::new();
                        for &(pid, lo, hi) in &explicit_members {
                            if let Some(l) = lo {
                                if hdr.max_timestamp_utc < l {
                                    continue;
                                }
                            }
                            if let Some(h) = hi {
                                if hdr.min_timestamp_utc > h {
                                    continue;
                                }
                            }
                            if seg.player_csr_entry(pid).is_some() {
                                seg_members.push((pid, lo, hi));
                            }
                        }
                        if seg_members.is_empty() {
                            None
                        } else {
                            Some((seg, seg_members))
                        }
                    } else {
                        Some((seg, Vec::new()))
                    }
                })
                .collect();

        let (mut rows, currency_counts, distinct_tournaments) = pg_pool.install(|| {
            candidate_segs
                .into_par_iter()
                .try_fold(
                    || {
                        (
                            Vec::<RawPt>::new(),
                            [0u64; 16],
                            FxGraphSet::<(u8, u64)>::default(),
                        )
                    },
                    |(mut local_rows, mut local_cc, mut local_dt), (seg, seg_members)| -> ApiResult<_> {
                        if client_cancelled.load(Ordering::Relaxed) {
                            return Err(ApiError::cancelled("player graph cancelled by client"));
                        }
                        let hands = seg.hands();
                        let th_slice = seg.tournament_hashes_slice();
                        let mut seg_pending: Vec<pd_model::PlayerHandRec> = Vec::new();
                        let mut push_matched_rec =
                            |hand: &pd_model::HandRec, rec: &pd_model::PlayerHandRec| {
                                let bb = hand.bb_units.max(1) as f64;
                                let net_bb = (rec.net_units as f64) / bb;
                                let ev_bb = (rec.ev_net_units as f64) / bb;
                                let rake_bb = (rec.rake_units as f64) / bb;
                                let net_cash = (rec.net_units as f64) / scale;
                                let ev_cash = (rec.ev_net_units as f64) / scale;
                                let rake_cash = (rec.rake_units as f64) / scale;
                                // Proportional player share of net splash fee/drop (works even on 0-rake hands!)
                                let net_splash_fee_units =
                                    (-hand.splash_units) - (-hand.rake_units).max(0);
                                let splash_share = if net_splash_fee_units != 0 {
                                    if hand.rake_units > 0 {
                                        (net_splash_fee_units as f64)
                                            * ((rec.rake_units.max(0) as f64)
                                                / (hand.rake_units as f64))
                                    } else {
                                        (net_splash_fee_units as f64)
                                            / (hand.n_players.max(1) as f64)
                                    }
                                } else {
                                    0.0
                                };
                                let splash_bb = splash_share / bb;
                                let splash_cash = splash_share / scale;
                                let is_sd = (rec.preflop_flags & pf_flags::WENT_TO_SD) != 0;

                                let ci = (hand.currency as usize).min(15);
                                local_cc[ci] += 1;
                                let thash = th_slice
                                    .and_then(|s| s.get(rec.hand_local_idx as usize).copied())
                                    .unwrap_or(0);
                                if thash != 0 {
                                    local_dt.insert((hand.room_id, thash));
                                }

                                local_rows.push(RawPt {
                                    ts: hand.timestamp_utc,
                                    uid: hand.hand_uid,
                                    net_bb,
                                    ev_bb,
                                    rake_bb,
                                    splash_bb,
                                    net_cash,
                                    ev_cash,
                                    rake_cash,
                                    splash_cash,
                                    is_sd,
                                    is_tourney: thash != 0
                                        || pd_model::GameFormat::from_u8(hand.format)
                                            .is_tournament(),
                                    seat_idx: rec.seat_idx,
                                });
                            };

                        // Zero-Zstd `hand_seats_hot` fast path only when overlays aren't needed AND
                        // scanning the full segment linearly beats CSR lookups:
                        // - non-CSR bulk (`!use_csr`), OR
                        // - large member set (`seg_members.len() >= 64`), OR
                        // - dense member coverage (`est_hands * 16 >= n_player_hands`).
                        // Sparse aliases/cohorts (e.g. 2-10 players with a handful of hands in a
                        // 100k-hand segment) stay on CSR (~5 ms) instead of scanning every seat.
                        let use_hot = if !apply_overlays {
                            seg.hand_seats_hot().filter(|_| {
                                should_use_hot_for_explicit_segment(
                                    use_csr,
                                    &seg_members,
                                    seg,
                                )
                            })
                        } else {
                            None
                        };

                        if let Some(hot) = use_hot {
                            let player_ids = hot.player_ids();
                            let upload_ids_col = hot.upload_ids_col();
                            for (hidx, hand) in hands.iter().enumerate() {
                                if (hidx & 4095) == 0 && client_cancelled.load(Ordering::Relaxed) {
                                    return Err(ApiError::cancelled(
                                        "player graph cancelled by client",
                                    ));
                                }
                                if has_tombstones
                                    && upload_ids_col.is_none()
                                    && tombstoned.contains(&hand.upload_id)
                                {
                                    continue;
                                }
                                if !compiled_qf.matches_hand_header(hand) {
                                    continue;
                                }
                                for slot in hot.hand_seat_range(hidx) {
                                    let pid = player_ids[slot];
                                    match &subject {
                                        Subject::SinglePlayer(target_pid) => {
                                            if pid != *target_pid {
                                                continue;
                                            }
                                        }
                                        Subject::Alias { .. } => {
                                            let ok = alias_map.as_ref().is_some_and(|m| {
                                                m.get(&pid).is_some_and(|ranges| {
                                                    ranges.iter().any(|&(lo, hi)| {
                                                        lo.is_none_or(|l| hand.timestamp_utc >= l)
                                                            && hi.is_none_or(|h| {
                                                                hand.timestamp_utc <= h
                                                            })
                                                    })
                                                })
                                            });
                                            if !ok {
                                                continue;
                                            }
                                        }
                                        Subject::Cohort { .. } => {
                                            if !cohort_set
                                                .as_ref()
                                                .is_some_and(|s| s.contains(&pid))
                                            {
                                                continue;
                                            }
                                        }
                                        Subject::AllPlayers | Subject::RoomFilter(_) => {}
                                    }
                                    if has_tombstones
                                        && upload_ids_col
                                            .is_some_and(|col| tombstoned.contains(&col[slot]))
                                    {
                                        continue;
                                    }
                                    let rec =
                                        hot.reconstruct_player_hand_rec(hidx as u32, slot, hand);
                                    if !compiled_qf.matches_hand(hand, &rec) {
                                        continue;
                                    }
                                    if need_dec_stacks {
                                        seg_pending.push(rec);
                                    } else {
                                        push_matched_rec(hand, &rec);
                                    }
                                }
                            }
                        } else if use_csr {
                            let mut recs = seg.read_multi_player_hands_ephemeral_cancellable(
                                &seg_members,
                                0,
                                false,
                                Some(&client_cancelled),
                                |raw_rec, min_ts, max_ts| {
                                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                        return false;
                                    }
                                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize)
                                    else {
                                        return false;
                                    };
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
                                    if apply_overlays {
                                        compiled_qf.matches_hand_non_card(hand, raw_rec)
                                    } else {
                                        compiled_qf.matches_hand(hand, raw_rec)
                                    }
                                },
                            )?;
                            // Deduplicate records when an alias has multiple overlapping member windows
                            // for the same player_id in this segment.
                            if seg_members.len() > 1 {
                                recs.sort_unstable_by_key(|r| {
                                    (r.hand_local_idx, r.player_id, r.seat_idx)
                                });
                                recs.dedup_by_key(|r| {
                                    (r.hand_local_idx, r.player_id, r.seat_idx)
                                });
                            }
                            for mut rec in recs {
                                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                    continue;
                                };
                                if apply_overlays {
                                    overlays.apply(&mut rec);
                                    if !compiled_qf.matches_hand(hand, &rec) {
                                        continue;
                                    }
                                }
                                if need_dec_stacks {
                                    seg_pending.push(rec);
                                } else {
                                    push_matched_rec(hand, &rec);
                                }
                            }
                        } else {
                            let mut blk_buf: Vec<pd_model::PlayerHandRec> = Vec::new();
                            let mut comp_buf: Vec<u8> = Vec::new();
                            seg.for_each_player_block_bulk_cancellable(
                                Some(&client_cancelled),
                                &mut blk_buf,
                                &mut comp_buf,
                                |blk| {
                                    for raw_rec in blk {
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
                                        match &subject {
                                            Subject::SinglePlayer(pid) => {
                                                if raw_rec.player_id != *pid {
                                                    continue;
                                                }
                                            }
                                            Subject::Alias { .. } => {
                                                let ok = alias_map.as_ref().is_some_and(|m| {
                                                    m.get(&raw_rec.player_id).is_some_and(
                                                        |ranges| {
                                                            ranges.iter().any(|&(lo, hi)| {
                                                                lo.is_none_or(|l| {
                                                                    hand.timestamp_utc >= l
                                                                }) && hi.is_none_or(|h| {
                                                                    hand.timestamp_utc <= h
                                                                })
                                                            })
                                                        },
                                                    )
                                                });
                                                if !ok {
                                                    continue;
                                                }
                                            }
                                            Subject::Cohort { .. } => {
                                                if !cohort_set
                                                    .as_ref()
                                                    .is_some_and(|s| s.contains(&raw_rec.player_id))
                                                {
                                                    continue;
                                                }
                                            }
                                            Subject::AllPlayers | Subject::RoomFilter(_) => {}
                                        }
                                        let mut rec = *raw_rec;
                                        if apply_overlays {
                                            overlays.apply(&mut rec);
                                        }
                                        if !compiled_qf.matches_hand(hand, &rec) {
                                            continue;
                                        }
                                        if need_dec_stacks {
                                            seg_pending.push(rec);
                                        } else {
                                            push_matched_rec(hand, &rec);
                                        }
                                    }
                                },
                            )?;
                        }

                        if need_dec_stacks && !seg_pending.is_empty() {
                            seg_pending.sort_unstable_by_key(|r| r.hand_local_idx);
                            let last_ev_blk = seg_pending
                                .last()
                                .map(|r| seg.event_block_for_hand_idx(r.hand_local_idx))
                                .unwrap_or(0);
                            let mut ev_cursor = pd_storage::EventSuperchunkCursor::new(seg);
                            for (pi, rec) in seg_pending.into_iter().enumerate() {
                                if (pi & 255) == 0 && client_cancelled.load(Ordering::Relaxed) {
                                    return Err(ApiError::cancelled(
                                        "player graph cancelled by client",
                                    ));
                                }
                                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                    continue;
                                };
                                let events = ev_cursor.hand_events_bounded(
                                    rec.hand_local_idx,
                                    last_ev_blk,
                                    Some(&client_cancelled),
                                )?;
                                if pd_stats::hand_matches_decision_stacks(
                                    hand,
                                    &rec,
                                    events,
                                    &compiled_qf,
                                ) {
                                    push_matched_rec(hand, &rec);
                                }
                            }
                        }

                        Ok((local_rows, local_cc, local_dt))
                    },
                )
                .try_reduce(
                    || {
                        (
                            Vec::<RawPt>::new(),
                            [0u64; 16],
                            FxGraphSet::<(u8, u64)>::default(),
                        )
                    },
                    |(mut ra, mut cca, mut dta), (mut rb, ccb, dtb)| {
                        if rb.len() > ra.len() {
                            std::mem::swap(&mut ra, &mut rb);
                        }
                        ra.extend(rb);
                        for i in 0..16 {
                            cca[i] += ccb[i];
                        }
                        dta.extend(dtb);
                        Ok((ra, cca, dta))
                    },
                )
        })?;

        pg_pool.install(|| {
            rows.par_sort_unstable_by(|a, b| {
                a.ts.cmp(&b.ts)
                    .then_with(|| a.uid.cmp(&b.uid))
                    .then_with(|| a.seat_idx.cmp(&b.seat_idx))
            });
        });

        let total_hands = rows.len() as u64;
        let dominant_currency = currency_counts
            .iter()
            .enumerate()
            .max_by_key(|(_, c)| **c)
            .map(|(idx, _)| Currency::from_u8(idx as u8))
            .unwrap_or(Currency::Usd);
        let currency_symbol = graph_currency_symbol(dominant_currency).to_string();

        let mut cum_net_bb = 0.0f64;
        let mut cum_ev_bb = 0.0f64;
        let mut cum_sd_bb = 0.0f64;
        let mut cum_nsd_bb = 0.0f64;
        let mut cum_rake_bb = 0.0f64;
        let mut cum_splash_bb = 0.0f64;

        let mut cum_net_cash = 0.0f64;
        let mut cum_ev_cash = 0.0f64;
        let mut cum_sd_cash = 0.0f64;
        let mut cum_nsd_cash = 0.0f64;
        let mut cum_rake_cash = 0.0f64;
        let mut cum_splash_cash = 0.0f64;

        let any_tourney = !distinct_tournaments.is_empty() || rows.iter().any(|r| r.is_tourney);
        let chips_all = !any_tourney;
        let mut chips_hands = 0u64;
        let mut cum_net_chips = 0.0f64;
        let mut cum_ev_chips = 0.0f64;
        let mut cum_sd_chips = 0.0f64;
        let mut cum_nsd_chips = 0.0f64;

        // Single-pass min/max-preserving bucket downsampling directly from `rows` (zero duplicate Vec!)
        let target_buckets = (max_points / 2).max(20);
        let use_buckets = rows.len() + 1 > max_points;
        let emit_every = if use_buckets {
            (rows.len() / target_buckets).max(1)
        } else {
            1
        };

        let mut points: Vec<PlayerGraphPointDto> =
            Vec::with_capacity((rows.len() + 1).min(max_points + 4));
        let first_ts = rows.first().map(|r| r.ts).unwrap_or(0);
        points.push(PlayerGraphPointDto {
            hand_index: 0,
            timestamp_utc: first_ts,
            net_bb: 0.0,
            ev_bb: 0.0,
            sd_bb: 0.0,
            nsd_bb: 0.0,
            net_cash: 0.0,
            ev_cash: 0.0,
            sd_cash: 0.0,
            nsd_cash: 0.0,
            net_chips: 0.0,
            ev_chips: 0.0,
            sd_chips: 0.0,
            nsd_chips: 0.0,
        });

        let mut bucket_min: Option<PlayerGraphPointDto> = None;
        let mut bucket_max: Option<PlayerGraphPointDto> = None;
        let mut in_bucket: usize = 0;

        for (i, r) in rows.iter().enumerate() {
            cum_net_bb += r.net_bb;
            cum_ev_bb += r.ev_bb;
            cum_rake_bb += r.rake_bb;
            cum_splash_bb += r.splash_bb;
            cum_net_cash += r.net_cash;
            cum_ev_cash += r.ev_cash;
            cum_rake_cash += r.rake_cash;
            cum_splash_cash += r.splash_cash;
            if r.is_sd {
                cum_sd_bb += r.net_bb;
                cum_sd_cash += r.net_cash;
            } else {
                cum_nsd_bb += r.net_bb;
                cum_nsd_cash += r.net_cash;
            }
            if chips_all || r.is_tourney {
                chips_hands += 1;
                cum_net_chips += r.net_cash;
                cum_ev_chips += r.ev_cash;
                if r.is_sd {
                    cum_sd_chips += r.net_cash;
                } else {
                    cum_nsd_chips += r.net_cash;
                }
            }
            let pt = PlayerGraphPointDto {
                hand_index: (i + 1) as u64,
                timestamp_utc: r.ts,
                net_bb: cum_net_bb,
                ev_bb: cum_ev_bb,
                sd_bb: cum_sd_bb,
                nsd_bb: cum_nsd_bb,
                net_cash: cum_net_cash,
                ev_cash: cum_ev_cash,
                sd_cash: cum_sd_cash,
                nsd_cash: cum_nsd_cash,
                net_chips: cum_net_chips,
                ev_chips: cum_ev_chips,
                sd_chips: cum_sd_chips,
                nsd_chips: cum_nsd_chips,
            };
            if !use_buckets {
                points.push(pt);
            } else {
                if bucket_min.as_ref().is_none_or(|m| pt.net_bb < m.net_bb) {
                    bucket_min = Some(pt.clone());
                }
                if bucket_max.as_ref().is_none_or(|m| pt.net_bb > m.net_bb) {
                    bucket_max = Some(pt);
                }
                in_bucket += 1;
                if in_bucket >= emit_every {
                    if let (Some(mn), Some(mx)) = (bucket_min.take(), bucket_max.take()) {
                        if mn.hand_index == mx.hand_index {
                            points.push(mn);
                        } else if mn.hand_index < mx.hand_index {
                            points.push(mn);
                            points.push(mx);
                        } else {
                            points.push(mx);
                            points.push(mn);
                        }
                    }
                    in_bucket = 0;
                }
            }
        }
        if use_buckets && total_hands > 0 {
            if let (Some(mn), Some(mx)) = (bucket_min.take(), bucket_max.take()) {
                if mn.hand_index == mx.hand_index {
                    points.push(mn);
                } else if mn.hand_index < mx.hand_index {
                    points.push(mn);
                    points.push(mx);
                } else {
                    points.push(mx);
                    points.push(mn);
                }
            }
            let last_ts = rows.last().map(|r| r.ts).unwrap_or(first_ts);
            let final_pt = PlayerGraphPointDto {
                hand_index: total_hands,
                timestamp_utc: last_ts,
                net_bb: cum_net_bb,
                ev_bb: cum_ev_bb,
                sd_bb: cum_sd_bb,
                nsd_bb: cum_nsd_bb,
                net_cash: cum_net_cash,
                ev_cash: cum_ev_cash,
                sd_cash: cum_sd_cash,
                nsd_cash: cum_nsd_cash,
                net_chips: cum_net_chips,
                ev_chips: cum_ev_chips,
                sd_chips: cum_sd_chips,
                nsd_chips: cum_nsd_chips,
            };
            if points.last().is_none_or(|p| p.hand_index != final_pt.hand_index) {
                points.push(final_pt);
            }
        }

        let fees_bb = cum_rake_bb + cum_splash_bb;
        let fees_cash = cum_rake_cash + cum_splash_cash;
        let rate = |v: f64| {
            if total_hands > 0 {
                Some((v / (total_hands as f64)) * 100.0)
            } else {
                None
            }
        };
        let chips_rate = |v: f64| {
            if chips_hands > 0 {
                Some((v / (chips_hands as f64)) * 100.0)
            } else {
                None
            }
        };
        let tournaments_count = distinct_tournaments.len() as u64;
        let cev_per_game =
            (tournaments_count > 0).then(|| cum_ev_chips / (tournaments_count as f64));
        let net_chips_per_game =
            (tournaments_count > 0).then(|| cum_net_chips / (tournaments_count as f64));

        Ok(PlayerGraphResponse {
            subject_label,
            subject_kind,
            total_hands,
            seat_hands: total_hands,
            tournaments_count,
            currency_symbol,
            eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
            net_bb: cum_net_bb,
            ev_bb: cum_ev_bb,
            sd_bb: cum_sd_bb,
            nsd_bb: cum_nsd_bb,
            rake_bb: cum_rake_bb,
            splash_bb: cum_splash_bb,
            fees_bb,
            net_cash: cum_net_cash,
            ev_cash: cum_ev_cash,
            sd_cash: cum_sd_cash,
            nsd_cash: cum_nsd_cash,
            rake_cash: cum_rake_cash,
            splash_cash: cum_splash_cash,
            fees_cash,
            net_chips: cum_net_chips,
            ev_chips: cum_ev_chips,
            sd_chips: cum_sd_chips,
            nsd_chips: cum_nsd_chips,
            bb_per_100: rate(cum_net_bb),
            ev_bb_per_100: rate(cum_ev_bb),
            sd_bb_per_100: rate(cum_sd_bb),
            nsd_bb_per_100: rate(cum_nsd_bb),
            chips_per_100: chips_rate(cum_net_chips),
            ev_chips_per_100: chips_rate(cum_ev_chips),
            sd_chips_per_100: chips_rate(cum_sd_chips),
            nsd_chips_per_100: chips_rate(cum_nsd_chips),
            cev_per_game,
            net_chips_per_game,
            points,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

/// Decide whether explicit player/alias/cohort graph scanning on `seg` should scan the full
/// segment via `hand_seats_hot` instead of CSR indexed lookups.
///
/// Scanning `hand_seats_hot` visits every seat in the segment; CSR only decompresses the exact
/// blocks containing `seg_members`. Only prefer `hand_seats_hot` when CSR is disabled, the
/// member set is large (`>= 64` members present in the segment), or the members account for at
/// least 1/16 of the segment's total seat records (`est_hands * 16 >= n_player_hands`).
#[inline]
fn should_use_hot_for_explicit_segment(
    use_csr: bool,
    seg_members: &[(u64, Option<i64>, Option<i64>)],
    seg: &pd_storage::SegmentReader,
) -> bool {
    if !use_csr || seg_members.len() >= 64 {
        return true;
    }
    let est_hands: u64 = seg_members
        .iter()
        .filter_map(|&(pid, _, _)| seg.player_csr_entry(pid))
        .map(|e| e.count as u64)
        .sum();
    est_hands.saturating_mul(16) >= seg.header().n_player_hands
}

#[cfg(test)]
mod ws5_player_graph_parity_tests {
    use super::*;
    use crate::state::ServerConfig;

    fn make_graph_hand(
        hid: u64,
        ts_day_hour_min: (u32, u32, u32),
        is_mtt: bool,
        p1: &str,
        p2: &str,
        p3: &str,
        p1_wins: bool,
    ) -> String {
        let (day, hour, min) = ts_day_hour_min;
        let header = if is_mtt {
            format!(
                "PokerStars Hand #{hid}: Tournament #77001, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/05/{day:02} {hour:02}:{min:02}:00 UTC\n\
                 Table '77001 1' 6-max Seat #1 is the button\n\
                 Seat 1: {p1} (10000 in chips)\n\
                 Seat 2: {p2} (10000 in chips)\n\
                 Seat 3: {p3} (10000 in chips)\n\
                 {p2}: posts small blind 50\n\
                 {p3}: posts big blind 100\n\
                 *** HOLE CARDS ***\n\
                 Dealt to {p1} [Ah Kd]\n"
            )
        } else {
            format!(
                "PokerStars Hand #{hid}:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/{day:02} {hour:02}:{min:02}:00 UTC\n\
                 Table 'GraphT' 6-max Seat #1 is the button\n\
                 Seat 1: {p1} ($100.00 in chips)\n\
                 Seat 2: {p2} ($100.00 in chips)\n\
                 Seat 3: {p3} ($100.00 in chips)\n\
                 {p2}: posts small blind $0.50\n\
                 {p3}: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to {p1} [Ah Kd]\n"
            )
        };
        if is_mtt {
            if p1_wins {
                format!(
                    "{header}\
                     {p1}: raises 150 to 250\n\
                     {p2}: folds\n\
                     {p3}: calls 150\n\
                     *** FLOP *** [As 7d 2c]\n\
                     {p3}: checks\n\
                     {p1}: bets 200\n\
                     {p3}: folds\n\
                     Uncalled bet (200) returned to {p1}\n\
                     {p1} collected 550 from pot\n\
                     *** SUMMARY ***\n\
                     Total pot 550 | Rake 0\n\
                     Board [As 7d 2c]\n\n"
                )
            } else {
                format!(
                    "{header}\
                     {p1}: raises 150 to 250\n\
                     {p2}: folds\n\
                     {p3}: calls 150\n\
                     *** FLOP *** [As 7d 2c]\n\
                     {p3}: bets 300\n\
                     {p1}: folds\n\
                     Uncalled bet (300) returned to {p3}\n\
                     {p3} collected 550 from pot\n\
                     *** SUMMARY ***\n\
                     Total pot 550 | Rake 0\n\
                     Board [As 7d 2c]\n\n"
                )
            }
        } else if p1_wins {
            format!(
                "{header}\
                 {p1}: raises $2.00 to $3.00\n\
                 {p2}: folds\n\
                 {p3}: calls $2.00\n\
                 *** FLOP *** [As 7d 2c]\n\
                 {p3}: checks\n\
                 {p1}: bets $3.00\n\
                 {p3}: folds\n\
                 Uncalled bet ($3.00) returned to {p1}\n\
                 {p1} collected $6.25 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $6.50 | Rake $0.25\n\
                 Board [As 7d 2c]\n\n"
            )
        } else {
            format!(
                "{header}\
                 {p1}: raises $2.00 to $3.00\n\
                 {p2}: folds\n\
                 {p3}: calls $2.00\n\
                 *** FLOP *** [As 7d 2c]\n\
                 {p3}: bets $4.00\n\
                 {p1}: folds\n\
                 Uncalled bet ($4.00) returned to {p3}\n\
                 {p3} collected $6.25 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $6.50 | Rake $0.25\n\
                 Board [As 7d 2c]\n\n"
            )
        }
    }

    #[tokio::test]
    async fn ws5_player_graph_single_alias50_overlap_cohort50_pool_and_filtered_parity() {
        let dir = std::env::temp_dir().join(format!(
            "pd_ws5_graph_parity_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.sqlite");
        let db_path = dir.join("graph.pddb");

        let state = AppState::new_with_config_path(ServerConfig::default(), cfg_path).unwrap();
        let (_, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

        // Segment 1 (overlapping timestamps: 12:00..12:49, cash, 50 distinct players Reg_00..Reg_49)
        let seg1_hands: Vec<String> = (0..50usize)
            .map(|i| {
                let p1 = format!("Reg_{i:02}");
                let p2 = format!("Reg_{:02}", (i + 1) % 50);
                let p3 = format!("Reg_{:02}", (i + 2) % 50);
                make_graph_hand(
                    5000 + i as u64,
                    (1, 12, i as u32),
                    false,
                    &p1,
                    &p2,
                    &p3,
                    i % 2 == 0,
                )
            })
            .collect();
        // Segment 2 (overlapping timestamps: 12:15..12:34, MTT, overlaps seg1 chronologically!)
        let seg2_hands: Vec<String> = (0..20usize)
            .map(|i| {
                let p1 = format!("Reg_{i:02}");
                let p2 = format!("Reg_{:02}", (i + 1) % 50);
                let p3 = format!("Reg_{:02}", (i + 2) % 50);
                make_graph_hand(
                    6000 + i as u64,
                    (1, 12, (15 + i) as u32),
                    true,
                    &p1,
                    &p2,
                    &p3,
                    true,
                )
            })
            .collect();
        {
            let (c1, q1) = crate::importer::process_hand_chunk(seg1_hands, true, 1);
            let (c2, q2) = crate::importer::process_hand_chunk(seg2_hands, true, 1);
            let mut db = db_arc.write().unwrap();
            db.ingest_hands("seg1_cash.txt", c1, q1).unwrap();
            db.ingest_hands("seg2_mtt.txt", c2, q2).unwrap();
        }

        let reg_ids: Vec<u64> = {
            let db = db_arc.read().unwrap();
            (0..50usize)
                .map(|i| {
                    db.resolve_player_id(Room::PokerStars, &format!("Reg_{i:02}"))
                        .unwrap()
                        .unwrap()
                })
                .collect()
        };

        // Create a 50-player Alias where Reg_00 ALSO appears twice with overlapping timestamp windows!
        // (Must NEVER double-count Reg_00 hands in the overlap!)
        let ts_lo = chrono::DateTime::parse_from_rfc3339("2026-05-01T12:00:00Z")
            .unwrap()
            .timestamp();
        let ts_mid = chrono::DateTime::parse_from_rfc3339("2026-05-01T12:25:00Z")
            .unwrap()
            .timestamp();
        let ts_hi = chrono::DateTime::parse_from_rfc3339("2026-05-01T12:59:00Z")
            .unwrap()
            .timestamp();
        let mut alias_members_json = vec![
            serde_json::json!({ "player_id": reg_ids[0], "min_timestamp_utc": ts_lo, "max_timestamp_utc": ts_mid + 300 }),
            serde_json::json!({ "player_id": reg_ids[0], "min_timestamp_utc": ts_mid - 300, "max_timestamp_utc": ts_hi }),
        ];
        for &pid in &reg_ids[1..] {
            alias_members_json.push(serde_json::json!({ "player_id": pid }));
        }
        let alias_id = {
            let mut cfg = state.global_config.lock().unwrap();
            cfg.upsert_alias(
                "Alias50Overlap",
                &serde_json::to_string(&alias_members_json).unwrap(),
            )
            .unwrap()
            .alias_id
        };

        // Create a 50-player Cohort (with an intentional duplicate player_id to verify dedup).
        let mut cohort_pids = reg_ids.clone();
        cohort_pids.push(reg_ids[0]);
        let cohort_id = {
            let mut db = db_arc.write().unwrap();
            db.create_cohort(
                "Cohort50Dup",
                "manual",
                "{}",
                "",
                &serde_json::to_string(&cohort_pids).unwrap(),
            )
            .unwrap()
            .cohort_id
        };

        // 1. Single player graph (Reg_00)
        let single = player_graph(
            State(state.clone()),
            Json(PlayerGraphRequest {
                subject: SubjectSpec::Player {
                    player_id: reg_ids[0],
                },
                filter: None,
                max_points: Some(450),
            }),
        )
        .await
        .unwrap()
        .0;
        // Reg_00 plays 3 hands in seg1 (i=0, 48, 49) + 1 hand in seg2 (i=0) = 4 hands.
        assert_eq!(single.total_hands, 4);
        assert_eq!(single.tournaments_count, 1);
        assert!(single.points.windows(2).all(|w| w[0].timestamp_utc <= w[1].timestamp_utc));

        // 2. 50-player Alias with overlapping windows MUST equal 50-player Cohort (exact dedup!).
        let alias50 = player_graph(
            State(state.clone()),
            Json(PlayerGraphRequest {
                subject: SubjectSpec::Alias { alias_id },
                filter: None,
                max_points: Some(450),
            }),
        )
        .await
        .unwrap()
        .0;
        let cohort50 = player_graph(
            State(state.clone()),
            Json(PlayerGraphRequest {
                subject: SubjectSpec::Cohort { cohort_id },
                filter: None,
                max_points: Some(450),
            }),
        )
        .await
        .unwrap()
        .0;
        // 70 total hands × 3 seats = 210 player-hand rows (zero double-counting!)
        assert_eq!(alias50.total_hands, 210);
        assert_eq!(cohort50.total_hands, 210);
        assert_eq!(alias50.tournaments_count, 1);
        assert_eq!(cohort50.tournaments_count, 1);
        assert!((alias50.net_bb - cohort50.net_bb).abs() < 1e-9);
        assert!((alias50.ev_bb - cohort50.ev_bb).abs() < 1e-9);
        assert!((alias50.rake_bb - cohort50.rake_bb).abs() < 1e-9);
        assert!(alias50.points.windows(2).all(|w| w[0].timestamp_utc <= w[1].timestamp_utc));

        // 3. Full Pool graph across overlapping segments (tests HandAgg integer sum + merge_cluster + .tmp_graph cleanup)
        let pool = player_graph(
            State(state.clone()),
            Json(PlayerGraphRequest {
                subject: SubjectSpec::All,
                filter: None,
                max_points: Some(450),
            }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(pool.total_hands, 70);
        assert_eq!(pool.seat_hands, 210);
        assert_eq!(pool.tournaments_count, 1);
        // Pool sum of net_bb equals -(total rake in bb) = -(50 * 0.25) = -12.50 bb!
        assert!(
            (pool.net_bb - (-12.5)).abs() < 1e-9,
            "pool net_bb ({}) must equal -total_rake (-12.5)",
            pool.net_bb
        );
        assert!((pool.rake_bb - 12.5).abs() < 1e-9);
        assert!((pool.net_bb - alias50.net_bb).abs() < 1e-9);
        assert!(pool.points.windows(2).all(|w| w[0].timestamp_utc <= w[1].timestamp_utc));
        assert!(
            !db_path.join(".tmp_graph").exists(),
            ".tmp_graph directory must be cleaned up after pool graph"
        );

        // 4. Filtered Pool graph (MTT only -> 20 hands, 0 rake, 0 net_bb sum across all seats!)
        let pool_mtt = player_graph(
            State(state.clone()),
            Json(PlayerGraphRequest {
                subject: SubjectSpec::All,
                filter: Some(FilterSpec {
                    game_formats: vec!["mtt".to_string()],
                    ..Default::default()
                }),
                max_points: Some(450),
            }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(pool_mtt.total_hands, 20);
        assert_eq!(pool_mtt.seat_hands, 60);
        assert_eq!(pool_mtt.tournaments_count, 1);
        assert!(pool_mtt.net_bb.abs() < 1e-9);
        assert!(pool_mtt.rake_bb.abs() < 1e-9);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws5_explicit_graph_use_hot_keeps_sparse_aliases_on_csr() {
        let dir = std::env::temp_dir().join(format!(
            "pd_ws5_use_hot_sparse_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = pd_storage::Database::open_or_create(&dir).unwrap();

        // Build 1 segment with 60 hands (180 player_hands total):
        // - SparseA and SparseB each appear in 2 hands (4 seats total; 4 * 16 = 64 < 180 -> CSR!)
        // - DenseHero appears in 30 hands (30 * 16 = 480 >= 180 -> hot scan!)
        let mut texts = Vec::with_capacity(60);
        for i in 0..60u64 {
            let p1 = if i < 2 {
                "SparseA".to_string()
            } else if i < 4 {
                "SparseB".to_string()
            } else if i < 34 {
                "DenseHero".to_string()
            } else {
                format!("FillerA{i}")
            };
            let p2 = format!("FillerB{i}");
            let p3 = format!("FillerC{i}");
            texts.push(make_graph_hand(
                900_000 + i,
                (1, 10 + (i / 60) as u32, (i % 60) as u32),
                false,
                &p1,
                &p2,
                &p3,
                (i % 2) == 0,
            ));
        }
        let (chunk, quality) = crate::importer::process_hand_chunk(texts, true, 1);
        db.ingest_hands("sparse_vs_dense.txt", chunk, quality).unwrap();

        let seg = &db.segments()[0];
        assert_eq!(seg.header().n_player_hands, 180);

        let sparse_a = db
            .resolve_player_id(pd_model::Room::PokerStars, "SparseA")
            .unwrap()
            .unwrap();
        let sparse_b = db
            .resolve_player_id(pd_model::Room::PokerStars, "SparseB")
            .unwrap()
            .unwrap();
        let dense_hero = db
            .resolve_player_id(pd_model::Room::PokerStars, "DenseHero")
            .unwrap()
            .unwrap();

        // Sparse 2-player alias (4/180 seats): MUST stay on CSR (not scan entire segment!).
        assert!(
            !should_use_hot_for_explicit_segment(
                true,
                &[(sparse_a, None, None), (sparse_b, None, None)],
                seg,
            ),
            "sparse 2-player alias must use CSR, not full-segment hot scan"
        );
        // Single sparse player: MUST stay on CSR.
        assert!(!should_use_hot_for_explicit_segment(
            true,
            &[(sparse_a, None, None)],
            seg,
        ));
        // Dense player (30/180 seats >= 1/16): SHOULD use hot scan.
        assert!(should_use_hot_for_explicit_segment(
            true,
            &[(dense_hero, None, None)],
            seg,
        ));
        // Non-CSR bulk: SHOULD use hot scan.
        assert!(should_use_hot_for_explicit_segment(false, &[], seg));
        // Large member set (>= 64 members): SHOULD use hot scan.
        let many_members: Vec<(u64, Option<i64>, Option<i64>)> =
            (0..64).map(|_| (sparse_a, None, None)).collect();
        assert!(should_use_hot_for_explicit_segment(
            true,
            &many_members,
            seg,
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
