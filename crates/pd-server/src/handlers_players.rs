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

pub fn aggregate_all_player_quick_stats_cancellable(
    db: &Database,
    cancel: &AtomicBool,
) -> ApiResult<HashMap<u64, PlayerQuickStats>> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("player quick stats scan cancelled"));
    }
    // Fast O(P) indexed read from incremental `meta.sqlite::player_summary` (< 5 ms even on 90M hands!)
    if !db.is_summary_dirty() && db.count_player_summaries()? > 0 {
        let rows = db.list_all_player_summaries_raw()?;
        if !rows.is_empty() {
            let mut map = HashMap::with_capacity(rows.len());
            for row in rows {
                map.insert(row.player_id, PlayerQuickStats::from(row));
            }
            return Ok(map);
        }
    }

    // The caller holds the database read lock. Scanning every event here would
    // prevent the importer from committing (or cancelling) its next chunk.
    if db.has_active_uploads() {
        return Err(ApiError::conflict(
            "Player summaries are being updated. Retry after the import finishes.",
        ));
    }
    if db.has_pending_finishes() {
        return Err(ApiError::conflict(
            "Player summaries are incomplete after an interrupted import. Refresh counters in Databases.",
        ));
    }

    // Legacy fallback only when opening an old read-only v1 DB without `player_summary`
    // or when summaries are marked dirty. Propagates corruption errors loudly instead of zeroing.
    let has_ev_overlays = db.has_live_ev_overlays();
    let overlays = db.card_overlay_view();
    let mut map: HashMap<u64, PlayerQuickStats> = HashMap::new();
    for seg in db.segments() {
        if cancel.load(Ordering::Relaxed) {
            return Err(ApiError::cancelled("player quick stats scan cancelled"));
        }
        let hdr = seg.header();
        if hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
            continue;
        }
        let mut scan_err: Option<pd_storage::StorageError> = None;
        let hands = seg.hands();
        if let Err(err) = seg.for_each_player_block_serial_cancellable(Some(cancel), |blk| {
            if scan_err.is_some() {
                return;
            }
            for rec in blk {
                if db.is_upload_tombstoned(rec.upload_id) {
                    continue;
                }
                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                    scan_err = Some(pd_storage::StorageError::Corrupt {
                        path: seg.dir().join("hands.bin"),
                        detail: format!(
                            "player_id {} hand_local_idx {} out of bounds (len={})",
                            rec.player_id,
                            rec.hand_local_idx,
                            hands.len()
                        ),
                    });
                    break;
                };
                let mut hand_buf = *hand;
                let mut rec_buf = *rec;
                if has_ev_overlays {
                    overlays.apply_hand(&mut hand_buf, &mut rec_buf);
                }
                if let Err(err) = seg.try_with_hand_events(hand, |events| {
                    let (acted, vpip, pfr) = preflop_acted_vpip_pfr(events, rec_buf.seat_idx);
                    let bb = hand_buf.bb_units.max(1) as f64;
                    let entry = map.entry(rec_buf.player_id).or_default();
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
                    entry.net_bb += (rec_buf.net_units as f64) / bb;
                    entry.ev_bb += (rec_buf.ev_net_units as f64) / bb;
                }) {
                    scan_err = Some(err);
                    break;
                }
            }
        }) {
            return Err(err.into());
        }
        if let Some(err) = scan_err {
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

pub fn quick_stats_for_player_live_checked(
    db: &Database,
    player_id: u64,
) -> ApiResult<PlayerQuickStats> {
    let mut st = PlayerQuickStats::default();
    db.try_for_each_player_hand_checked(player_id, |hand, rec, events| {
        accumulate_quick_stats_raw(&mut st, hand, rec, events);
        Ok(())
    })?;
    Ok(st)
}

pub fn quick_stats_for_player_checked(
    db: &Database,
    player_id: u64,
) -> ApiResult<PlayerQuickStats> {
    if !db.is_summary_dirty() && db.count_player_summaries()? > 0 {
        return Ok(db
            .get_player_summary(player_id)?
            .map(PlayerQuickStats::from)
            .unwrap_or_default());
    }
    quick_stats_for_player_live_checked(db, player_id)
}

fn collect_csr_hit_segments(
    db: &Database,
    candidate_indices: &[usize],
    player_id: u64,
    is_cancelled: &dyn Fn() -> bool,
) -> ApiResult<Option<(Vec<usize>, usize)>> {
    let segments = db.segments();
    let mut hits = Vec::new();
    let mut hands_cap = 0usize;
    for (idx, &seg_idx) in candidate_indices.iter().enumerate() {
        if (idx & 63) == 0 && is_cancelled() {
            return Ok(None);
        }
        let Some(seg) = segments.get(seg_idx) else {
            continue;
        };
        if let Some(entry) = seg.checked_player_csr_entry_for_scan(player_id)? {
            if entry.count > 0 {
                hits.push(seg_idx);
                hands_cap = hands_cap.saturating_add(entry.count as usize);
            }
        }
    }
    Ok(Some((hits, hands_cap)))
}

/// Cooperatively cancellable, bounded-work discipline-scoped quick stats for `player_id`.
///
/// Uses `O(1)` `meta.sqlite::player_summary` directly when the player has zero hands in segments
/// containing other disciplines, or subtracts the small non-target discipline subset (`summary - other`)
/// / scans only target segments directly when faster, bounded by `QUICK_STATS_MAX_FAST_SEGS` &
/// `QUICK_STATS_MAX_FAST_HANDS` so multi-hundred-million-hand DBs never stall Replayer opens.
/// Returns `None` if cancelled via `is_cancelled()`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReplayerQuickStats {
    pub stats: PlayerQuickStats,
    pub stats_unavailable: bool,
    pub stats_status: Option<&'static str>,
    pub game_scoped: bool,
}

pub fn quick_stats_for_player_game_cancellable(
    db: &Database,
    player_id: u64,
    game_type: GameType,
    is_cancelled: &dyn Fn() -> bool,
) -> ApiResult<ReplayerQuickStats> {
    if is_cancelled() {
        return Err(ApiError::cancelled("hand detail cancelled by client"));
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
        return Ok(ReplayerQuickStats {
            stats: quick_stats_for_player_checked(db, player_id)?,
            stats_unavailable: false,
            stats_status: None,
            game_scoped: true,
        });
    }

    let summary_opt = if db.is_summary_dirty() {
        None
    } else {
        db.get_player_summary(player_id)?
    };
    if summary_opt.is_none() && !db.is_summary_dirty() && db.count_player_summaries()? > 0 {
        return Ok(ReplayerQuickStats {
            stats: PlayerQuickStats::default(),
            stats_unavailable: false,
            stats_status: None,
            game_scoped: true,
        });
    }

    // Strategy A (`summary - non_target_hands`): check CSR only on `other_segs` (e.g. mixed segments)
    let mut other_plan: Option<(Vec<usize>, usize)> = None;
    if summary_opt.is_some() {
        let (hits, cap) = collect_csr_hit_segments(db, &other_segs, player_id, is_cancelled)?
            .ok_or_else(|| ApiError::cancelled("hand detail cancelled by client"))?;
        if hits.is_empty() {
            return Ok(ReplayerQuickStats {
                stats: PlayerQuickStats::from(summary_opt.unwrap()),
                stats_unavailable: false,
                stats_status: None,
                game_scoped: true,
            });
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
        let (hits, cap) = collect_csr_hit_segments(db, &target_segs, player_id, is_cancelled)?
            .ok_or_else(|| ApiError::cancelled("hand detail cancelled by client"))?;
        if hits.is_empty() {
            return Ok(ReplayerQuickStats {
                stats: PlayerQuickStats::default(),
                stats_unavailable: false,
                stats_status: None,
                game_scoped: true,
            });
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
        (false, false) => {
            let hands = if let Some(sum) = summary_opt {
                sum.hands
            } else {
                db.try_player_hand_count_cancellable(player_id, is_cancelled)
                    .map_err(|e| match e {
                        pd_storage::StorageError::Cancelled => {
                            ApiError::cancelled("hand detail cancelled by client")
                        }
                        other => ApiError::from(other),
                    })?
            };
            return Ok(ReplayerQuickStats {
                stats: PlayerQuickStats {
                    hands,
                    ..PlayerQuickStats::default()
                },
                stats_unavailable: true,
                stats_status: Some("budget_exceeded"),
                game_scoped: other_segs.is_empty(),
            });
        }
    };

    if use_strategy_a {
        let summary = summary_opt.unwrap();
        let (other_hits, _) = other_plan.unwrap();
        let mut other_st = PlayerQuickStats::default();
        let ok = db.scan_player_game_segments_cancellable(
            player_id,
            &other_hits,
            game_type,
            false,
            is_cancelled,
            |hand, rec, events| accumulate_quick_stats_raw(&mut other_st, hand, rec, events),
        )?;
        if !ok {
            return Err(ApiError::cancelled("hand detail cancelled by client"));
        }
        let base = PlayerQuickStats::from(summary);
        let rem_hands = base.hands.saturating_sub(other_st.hands);
        if rem_hands == 0 {
            return Ok(ReplayerQuickStats {
                stats: PlayerQuickStats::default(),
                stats_unavailable: false,
                stats_status: None,
                game_scoped: true,
            });
        }
        let clean = |v: f64| if v.abs() < 1e-9 { 0.0 } else { v };
        Ok(ReplayerQuickStats {
            stats: PlayerQuickStats {
                hands: rem_hands,
                vpip_opps: base.vpip_opps.saturating_sub(other_st.vpip_opps),
                vpip_acts: base.vpip_acts.saturating_sub(other_st.vpip_acts),
                pfr_acts: base.pfr_acts.saturating_sub(other_st.pfr_acts),
                net_bb: clean(base.net_bb - other_st.net_bb),
                ev_bb: clean(base.ev_bb - other_st.ev_bb),
            },
            stats_unavailable: false,
            stats_status: None,
            game_scoped: true,
        })
    } else {
        let (target_hits, _) = target_plan.unwrap();
        let mut st = PlayerQuickStats::default();
        let ok = db.scan_player_game_segments_cancellable(
            player_id,
            &target_hits,
            game_type,
            true,
            is_cancelled,
            |hand, rec, events| accumulate_quick_stats_raw(&mut st, hand, rec, events),
        )?;
        if !ok {
            return Err(ApiError::cancelled("hand detail cancelled by client"));
        }
        Ok(ReplayerQuickStats {
            stats: st,
            stats_unavailable: false,
            stats_status: None,
            game_scoped: true,
        })
    }
}

/// Discipline-scoped quick stats for `player_id` (used by Replayer seat tooltips so mixed NLH + PLO4
/// databases never blend VPIP/PFR across disciplines, while single-discipline DBs stay O(1) via `player_summary`).
pub fn quick_stats_for_player_game(
    db: &Database,
    player_id: u64,
    game_type: GameType,
) -> PlayerQuickStats {
    quick_stats_for_player_game_cancellable(db, player_id, game_type, &|| false)
        .map(|r| r.stats)
        .unwrap_or_default()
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
    pub net_bb: Option<f64>,
    pub ev_bb: Option<f64>,
    pub bb_per_100: Option<f64>,
    pub ev_bb_per_100: Option<f64>,
    pub mark: Option<String>,
    pub note: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stats_unavailable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats_status: Option<&'static str>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ev_backfill_pending: bool,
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
        let ev_backfill_pending = db.has_ev_overlay_backfill_pending();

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
            let summary_clean = !db.is_summary_dirty()
                && (db.count_player_summaries()? > 0 || db.fast_live_hand_count() == 0);
            let item = if summary_clean {
                let st = db
                    .get_player_summary(pid)?
                    .map(PlayerQuickStats::from)
                    .unwrap_or_default();
                PlayerListItemDto {
                    player_id: p.player_id,
                    room: room.as_str().to_string(),
                    room_id: p.room_id,
                    name: p.name,
                    hands: st.hands,
                    vpip_pct: st.vpip_pct(),
                    pfr_pct: st.pfr_pct(),
                    net_bb: Some(st.net_bb),
                    ev_bb: (!ev_backfill_pending).then_some(st.ev_bb),
                    bb_per_100: st.bb_per_100(),
                    ev_bb_per_100: (!ev_backfill_pending)
                        .then(|| st.ev_bb_per_100())
                        .flatten(),
                    mark,
                    note,
                    stats_unavailable: false,
                    stats_status: None,
                    ev_backfill_pending,
                }
            } else {
                let exact_hands = db.try_player_hand_count(pid)?;
                if exact_hands <= QUICK_STATS_MAX_FAST_HANDS as u64 {
                    let st = quick_stats_for_player_live_checked(&db, pid)?;
                    PlayerListItemDto {
                        player_id: p.player_id,
                        room: room.as_str().to_string(),
                        room_id: p.room_id,
                        name: p.name,
                        hands: st.hands,
                        vpip_pct: st.vpip_pct(),
                        pfr_pct: st.pfr_pct(),
                        net_bb: Some(st.net_bb),
                        ev_bb: (!ev_backfill_pending).then_some(st.ev_bb),
                        bb_per_100: st.bb_per_100(),
                        ev_bb_per_100: (!ev_backfill_pending)
                            .then(|| st.ev_bb_per_100())
                            .flatten(),
                        mark,
                        note,
                        stats_unavailable: false,
                        stats_status: None,
                        ev_backfill_pending,
                    }
                } else {
                    // Never fall back to stale SQLite summaries or fabricated 0.0 totals when dirty.
                    PlayerListItemDto {
                        player_id: p.player_id,
                        room: room.as_str().to_string(),
                        room_id: p.room_id,
                        name: p.name,
                        hands: exact_hands,
                        vpip_pct: None,
                        pfr_pct: None,
                        net_bb: None,
                        ev_bb: None,
                        bb_per_100: None,
                        ev_bb_per_100: None,
                        mark,
                        note,
                        stats_unavailable: true,
                        stats_status: Some("rebuilding"),
                        ev_backfill_pending,
                    }
                }
            };
            return Ok(ListPlayersResponse {
                total: 1,
                limit,
                offset,
                players: vec![item],
            });
        }

        // Primary O(log P) path: read directly from incremental `meta.sqlite::player_summary` (< 5 ms on 90M hands!)
        let summary_count = db.count_player_summaries()?;
        if !db.is_summary_dirty() && (summary_count > 0 || db.fast_live_hand_count() == 0) {
            let page_sort = if sort_by == "ev_bb" && ev_backfill_pending {
                "hands"
            } else {
                sort_by.as_str()
            };
            let page = db.query_player_summaries(&PlayerSummaryQuery {
                room_id: room_filter.map(|r| r as u8),
                name_contains: query_needle.as_deref(),
                min_hands: None,
                sort_by: page_sort,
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
                        net_bb: Some(s.net_bb_sum),
                        ev_bb: (!ev_backfill_pending).then_some(s.ev_bb_sum),
                        bb_per_100: s.bb_per_100(),
                        ev_bb_per_100: (!ev_backfill_pending)
                            .then(|| s.ev_bb_per_100())
                            .flatten(),
                        mark,
                        note,
                        stats_unavailable: false,
                        stats_status: None,
                        ev_backfill_pending,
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

        // Opening a large interrupted database skips the synchronous summary rebuild.
        // The UI's automatic limit=1 request must not start an equivalent scan.
        if db.is_summary_dirty() && db.fast_live_hand_count() > 1_000_000
            && !db.has_active_uploads() && !db.has_pending_finishes()
        {
            return Err(ApiError::conflict(
                "Player summaries are incomplete. Refresh counters in Databases before listing players.",
            ));
        }
        // Legacy or dirty-summary fallback: unbounded filtered SQLite enumeration + propagated errors
        let quick = aggregate_all_player_quick_stats_cancellable(&db, &AtomicBool::new(false))?;
        let raw_players = db.list_all_players_filtered(room_filter, query_needle.as_deref())?;
        let mut items: Vec<PlayerListItemDto> = Vec::with_capacity(raw_players.len());
        for p in raw_players {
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
                net_bb: Some(st.net_bb),
                ev_bb: (!ev_backfill_pending).then_some(st.ev_bb),
                bb_per_100: st.bb_per_100(),
                ev_bb_per_100: (!ev_backfill_pending)
                    .then(|| st.ev_bb_per_100())
                    .flatten(),
                mark: None,
                note: String::new(),
                stats_unavailable: false,
                stats_status: None,
                ev_backfill_pending,
            });
        }

        match sort_by.as_str() {
            "name" => items.sort_by(|a, b| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
                    .then_with(|| b.hands.cmp(&a.hands))
            }),
            "net_bb" => items.sort_by(|a, b| {
                b.net_bb
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&a.net_bb.unwrap_or(f64::NEG_INFINITY))
                    .then_with(|| b.hands.cmp(&a.hands))
            }),
            "ev_bb" if !ev_backfill_pending => items.sort_by(|a, b| {
                b.ev_bb
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&a.ev_bb.unwrap_or(f64::NEG_INFINITY))
                    .then_with(|| b.hands.cmp(&a.hands))
            }),
            "vpip" => items.sort_by(|a, b| {
                b.vpip_pct
                    .unwrap_or(-1.0)
                    .total_cmp(&a.vpip_pct.unwrap_or(-1.0))
                    .then_with(|| b.hands.cmp(&a.hands))
            }),
            "pfr" => items.sort_by(|a, b| {
                b.pfr_pct
                    .unwrap_or(-1.0)
                    .total_cmp(&a.pfr_pct.unwrap_or(-1.0))
                    .then_with(|| b.hands.cmp(&a.hands))
            }),
            _ => items.sort_by(|a, b| b.hands.cmp(&a.hands).then_with(|| a.player_id.cmp(&b.player_id))),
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

fn alias_summary_flags(db_opt: Option<&Database>) -> ApiResult<(bool, bool)> {
    match db_opt {
        Some(db) => {
            let is_dirty = db.is_summary_dirty();
            let cnt = if is_dirty {
                0
            } else {
                db.count_player_summaries()?
            };
            Ok((
                !is_dirty && cnt > 0,
                (is_dirty || cnt == 0) && db.fast_live_hand_count() <= 50_000,
            ))
        }
        None => Ok((false, false)),
    }
}

fn member_hands_in_db(
    db: &Database,
    pid: u64,
    has_summary_rows: bool,
    _allow_scan_fallback: bool,
) -> ApiResult<u64> {
    if has_summary_rows && !db.is_summary_dirty() {
        return Ok(db.get_player_summary(pid)?.map_or(0, |sum| sum.hands));
    }
    Ok(db.try_player_hand_count(pid)?)
}

fn alias_full_period_bounds(
    db_opt: Option<&Database>,
    has_summary_rows: bool,
) -> Option<(i64, i64)> {
    let db = db_opt?;
    if !has_summary_rows || db.is_summary_dirty() || !db.tombstoned_uploads().is_empty() {
        return None;
    }
    let mut first = i64::MAX;
    let mut last = i64::MIN;
    for seg in db.segments() {
        let hdr = seg.header();
        if hdr.n_hands == 0 {
            continue;
        }
        first = first.min(hdr.min_timestamp_utc);
        last = last.max(hdr.max_timestamp_utc);
    }
    (first <= last).then_some((first, last))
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
    let mut seen_missing: HashSet<(u8, String)> = HashSet::new();
    for (rid, raw_name) in pairs {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = (*rid, trimmed.to_ascii_lowercase());
        if !pid_cache.contains_key(&key) && seen_missing.insert(key) {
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
    if has_summary_rows && !db.is_summary_dirty() {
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
        need_pids.sort_unstable();
        need_pids.dedup();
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
                let rid_opt = pd_storage::resolve_alias_member_room(obj).map(|r| r as u8);
                let pname = pd_storage::resolve_alias_member_name(obj);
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
) -> ApiResult<u64> {
    if let Some(&h) = hands_cache.get(&pid) {
        return Ok(h);
    }
    let h = member_hands_in_db(db, pid, has_summary_rows, allow_scan_fallback)?;
    hands_cache.insert(pid, h);
    Ok(h)
}

fn ensure_alias_full_period_csr_index(
    db: &Database,
    csr_checked: &mut bool,
) -> ApiResult<()> {
    if *csr_checked {
        return Ok(());
    }
    for seg in db.segments() {
        if seg.header().n_hands == 0 {
            continue;
        }
        seg.ensure_csr_index_valid()?;
    }
    *csr_checked = true;
    Ok(())
}

fn verify_legacy_full_period_csr_pids(
    db: &Database,
    pids: &mut Vec<u64>,
) -> ApiResult<()> {
    pids.sort_unstable();
    pids.dedup();
    if pids.is_empty() {
        return Ok(());
    }
    for seg in db.segments() {
        if seg.header().n_hands == 0 {
            continue;
        }
        seg.ensure_csr_index_valid()?;
        let has_csr_hash = seg.segment_binding().is_some() || seg.ensure_csr_integrity()?;
        if has_csr_hash {
            continue;
        }
        let mut blk_cache = HashMap::new();
        for &pid in pids.iter() {
            let _ = seg.checked_player_csr_entry_with_cache(pid, &mut blk_cache)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn alias_record_to_dto_cached(
    db_opt: Option<&Database>,
    rec: AliasRecord,
    has_summary_rows: bool,
    allow_scan_fallback: bool,
    full_period_bounds: Option<(i64, i64)>,
    pid_cache: &mut HashMap<(u8, String), Option<u64>>,
    hands_cache: &mut HashMap<u64, u64>,
    window_hands_cache: &mut HashMap<(u64, Option<i64>, Option<i64>), u64>,
    csr_checked: &mut bool,
    legacy_verify_pids: &mut Vec<u64>,
) -> ApiResult<AliasDto> {
    let arr = crate::state::parse_alias_members_array(&rec.name, &rec.members_json)?;
    let mut members = Vec::new();
    let mut matched_members = 0usize;
    let mut total_hands = 0u64;
    let mut seen_pids: HashSet<u64> = HashSet::new();
    let mut member_ranges_by_pid: std::collections::BTreeMap<u64, Vec<(i64, i64)>> =
        std::collections::BTreeMap::new();

    for item in &arr {
        if let Some(pid) = item.as_u64() {
            let (room_s, pname, rid, resolved_pid, hands) = match db_opt {
                Some(db) => match db.try_player_name_owned(pid)? {
                    Some((r, n)) => {
                        let h = member_hands_in_db_cached(
                            db,
                            pid,
                            has_summary_rows,
                            allow_scan_fallback,
                            hands_cache,
                        )?;
                        if seen_pids.insert(pid) {
                            matched_members += 1;
                        }
                        member_ranges_by_pid
                            .entry(pid)
                            .or_default()
                            .push((i64::MIN, i64::MAX));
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
            let mut rid_opt = pd_storage::resolve_alias_member_room(obj).map(|r| r as u8);
            let mut room_s = if let Some(rid) = rid_opt {
                let r = Room::from_u8(rid);
                if r != Room::Unknown {
                    Some(r.as_str().to_string())
                } else {
                    obj.get("room").and_then(|v| v.as_str()).map(String::from)
                }
            } else {
                obj.get("room").and_then(|v| v.as_str()).map(String::from)
            };
            let mut pname = pd_storage::resolve_alias_member_name(obj).map(String::from);
            let min_ts = obj
                .get("min_timestamp_utc")
                .or_else(|| obj.get("from_ts"))
                .and_then(|v| v.as_i64());
            let max_ts = obj
                .get("max_timestamp_utc")
                .or_else(|| obj.get("to_ts"))
                .and_then(|v| v.as_i64());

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
                                let resolved = db.resolve_player_id(room, n)?;
                                pid_cache.insert(cache_key, resolved);
                                resolved
                            }
                        } else {
                            None
                        }
                    } else if let Some(p) = stored_pid {
                        if let Some((r, n)) = db.try_player_name_owned(p)? {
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
                            if let Some((r, n)) = db.try_player_name_owned(p)? {
                                rid_opt.get_or_insert(r as u8);
                                room_s.get_or_insert_with(|| r.as_str().to_string());
                                pname.get_or_insert(n);
                            }
                        }
                        let mut lo = min_ts.unwrap_or(i64::MIN);
                        let mut hi = max_ts.unwrap_or(i64::MAX);
                        let mut push_range = lo <= hi;
                        let h = if lo > hi {
                            0
                        } else if full_period_bounds
                            .is_some_and(|(first, last)| lo <= first && hi >= last)
                        {
                            if min_ts.is_some() || max_ts.is_some() {
                                ensure_alias_full_period_csr_index(db, csr_checked)?;
                                legacy_verify_pids.push(p);
                            }
                            lo = i64::MIN;
                            hi = i64::MAX;
                            member_hands_in_db_cached(
                                db,
                                p,
                                has_summary_rows,
                                allow_scan_fallback,
                                hands_cache,
                            )?
                        } else if full_period_bounds
                            .is_some_and(|(first, last)| hi < first || lo > last)
                        {
                            push_range = false;
                            0
                        } else if min_ts.is_some() || max_ts.is_some() {
                            let wkey = (p, min_ts, max_ts);
                            if let Some(&cached) = window_hands_cache.get(&wkey) {
                                cached
                            } else {
                                let counted =
                                    db.count_player_hands_in_time_window(p, min_ts, max_ts)?;
                                window_hands_cache.insert(wkey, counted);
                                counted
                            }
                        } else {
                            member_hands_in_db_cached(
                                db,
                                p,
                                has_summary_rows,
                                allow_scan_fallback,
                                hands_cache,
                            )?
                        };
                        if seen_pids.insert(p) {
                            matched_members += 1;
                        }
                        if push_range {
                            member_ranges_by_pid.entry(p).or_default().push((lo, hi));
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
                min_timestamp_utc: min_ts,
                max_timestamp_utc: max_ts,
                hands,
            });
        }
    }
    if let Some(db) = db_opt {
        for (pid, mut ranges) in member_ranges_by_pid {
            ranges.sort_unstable();
            let mut merged: Vec<(i64, i64)> = Vec::with_capacity(ranges.len());
            for (lo, hi) in ranges {
                if let Some(last) = merged.last_mut() {
                    if lo <= last.1.saturating_add(1) {
                        last.1 = last.1.max(hi);
                        continue;
                    }
                }
                merged.push((lo, hi));
            }
            let pid_unique = if merged.is_empty() {
                0
            } else if merged.len() == 1
                && (merged[0] == (i64::MIN, i64::MAX)
                    || full_period_bounds
                        .is_some_and(|(first, last)| merged[0].0 <= first && merged[0].1 >= last))
            {
                if merged[0] != (i64::MIN, i64::MAX) {
                    ensure_alias_full_period_csr_index(db, csr_checked)?;
                    legacy_verify_pids.push(pid);
                }
                member_hands_in_db_cached(
                    db,
                    pid,
                    has_summary_rows,
                    allow_scan_fallback,
                    hands_cache,
                )?
            } else if merged.len() == 1 {
                let (lo, hi) = merged[0];
                let lo_opt = (lo != i64::MIN).then_some(lo);
                let hi_opt = (hi != i64::MAX).then_some(hi);
                let wkey = (pid, lo_opt, hi_opt);
                if let Some(&cached) = window_hands_cache.get(&wkey) {
                    cached
                } else {
                    let counted = db.count_player_hands_in_time_window(pid, lo_opt, hi_opt)?;
                    window_hands_cache.insert(wkey, counted);
                    counted
                }
            } else {
                let win_opts: Vec<(Option<i64>, Option<i64>)> = merged
                    .into_iter()
                    .map(|(lo, hi)| {
                        (
                            (lo != i64::MIN).then_some(lo),
                            (hi != i64::MAX).then_some(hi),
                        )
                    })
                    .collect();
                db.count_player_hands_in_time_windows(pid, &win_opts)?
            };
            total_hands = total_hands.saturating_add(pid_unique);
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

    Ok(AliasDto {
        alias_id: rec.alias_id,
        name: rec.name,
        members,
        matched_members,
        total_hands,
        folder: rec.folder,
        created_at: rec.created_at,
    })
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
                state_cl.migrate_legacy_db_aliases_if_needed(&db, p)?;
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
        let (has_summary_rows, allow_scan_fallback) = alias_summary_flags(db_opt)?;
        let full_period_bounds = alias_full_period_bounds(db_opt, has_summary_rows);
        let mut pid_cache: HashMap<(u8, String), Option<u64>> = HashMap::new();
        let mut hands_cache: HashMap<u64, u64> = HashMap::new();
        let mut window_hands_cache: HashMap<(u64, Option<i64>, Option<i64>), u64> = HashMap::new();
        let mut csr_checked = false;
        let mut legacy_verify_pids: Vec<u64> = Vec::new();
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
                    full_period_bounds,
                    &mut pid_cache,
                    &mut hands_cache,
                    &mut window_hands_cache,
                    &mut csr_checked,
                    &mut legacy_verify_pids,
                )
            })
            .collect::<ApiResult<Vec<_>>>()?;
        if let Some(db) = db_opt {
            legacy_verify_pids.sort_unstable();
            legacy_verify_pids.dedup();
            if legacy_verify_pids.len() <= 256 {
                verify_legacy_full_period_csr_pids(db, &mut legacy_verify_pids)?;
            }
        }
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
        let (has_summary_rows, allow_scan_fallback) = alias_summary_flags(db_opt)?;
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
                    if let Some((r, n)) = db.try_player_name_owned(p)? {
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

        // Pre-evaluate full member resolution & hand counts BEFORE mutating `global_config`
        // so failed CSR/SQLite lookups return 5xx without leaving persisted alias mutations.
        let preview_rec = AliasRecord {
            alias_id: req.alias_id.unwrap_or(0),
            name: name.clone(),
            members_json: members_json.clone(),
            folder: req.folder.clone().unwrap_or_default(),
            created_at: 0,
        };
        let full_period_bounds = alias_full_period_bounds(db_opt, has_summary_rows);
        let mut window_hands_cache: HashMap<(u64, Option<i64>, Option<i64>), u64> = HashMap::new();
        let mut csr_checked = false;
        let mut legacy_verify_pids: Vec<u64> = Vec::new();
        let mut dto = alias_record_to_dto_cached(
            db_opt,
            preview_rec,
            has_summary_rows,
            allow_scan_fallback,
            full_period_bounds,
            &mut pid_cache,
            &mut hands_cache,
            &mut window_hands_cache,
            &mut csr_checked,
            &mut legacy_verify_pids,
        )?;
        if let Some(db) = db_opt {
            verify_legacy_full_period_csr_pids(db, &mut legacy_verify_pids)?;
        }
        drop(db_guard);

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
        dto.alias_id = rec.alias_id;
        dto.name = rec.name;
        dto.folder = rec.folder;
        dto.created_at = rec.created_at;
        Ok(dto)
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
        let (has_summary_rows, allow_scan_fallback) = alias_summary_flags(db_opt)?;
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
                    )?;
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

        let (batch_items, mut preview_dtos, skipped, total_member_links) = {
            let db_guard = match active_opt {
                Some((_, ref db_arc)) => Some(
                    db_arc
                        .read()
                        .map_err(|_| ApiError::internal("db lock poisoned"))?,
                ),
                None => None,
            };
            let db_opt = db_guard.as_deref();
            let (has_summary_rows, allow_scan_fallback) = alias_summary_flags(db_opt)?;
            let full_period_bounds = alias_full_period_bounds(db_opt, has_summary_rows);
            let mut window_hands_cache: HashMap<(u64, Option<i64>, Option<i64>), u64> =
                HashMap::new();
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
            let mut preview_dtos: Vec<AliasDto> = Vec::new();
            let mut csr_checked = false;
            let mut legacy_verify_pids: Vec<u64> = Vec::new();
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
                let preview = AliasRecord {
                    alias_id: 0,
                    name: name.to_string(),
                    members_json: members_json.clone(),
                    folder: String::new(),
                    created_at: 0,
                };
                preview_dtos.push(alias_record_to_dto_cached(
                    db_opt,
                    preview,
                    has_summary_rows,
                    allow_scan_fallback,
                    full_period_bounds,
                    &mut pid_cache,
                    &mut hands_cache,
                    &mut window_hands_cache,
                    &mut csr_checked,
                    &mut legacy_verify_pids,
                )?);
                batch_items.push((name.to_string(), members_json, None));
            }
            if let Some(db) = db_opt {
                verify_legacy_full_period_csr_pids(db, &mut legacy_verify_pids)?;
            }
            (batch_items, preview_dtos, skipped, total_member_links)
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
        for (dto, rec) in preview_dtos.iter_mut().zip(saved_recs.into_iter()) {
            dto.alias_id = rec.alias_id;
            dto.name = rec.name;
            dto.folder = rec.folder;
            dto.created_at = rec.created_at;
        }

        Ok(ImportH2nAliasesResponse {
            imported,
            skipped,
            total_member_links,
            aliases: preview_dtos,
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
                let enforce_filtered_min_hands =
                    rule.min_hands > 0 && (!qf.is_unfiltered_for_summary() || db.is_summary_dirty());
                let mut eval_ids: Vec<&str> = stat_ids.clone();
                if enforce_filtered_min_hands
                    && !eval_ids.iter().any(|s| s.eq_ignore_ascii_case("HANDS"))
                {
                    eval_ids.push("HANDS");
                }
                let per_player = StatEngine::compute_per_player_cancellable(
                    &db,
                    &registry,
                    &qf,
                    &eval_ids,
                    rule.min_hands,
                    None,
                    &is_aborted,
                )?;
                for (pid, res) in per_player {
                    if enforce_filtered_min_hands
                        && !res
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("HANDS"))
                            .is_some_and(|(_, r)| r.opps >= rule.min_hands)
                    {
                        continue;
                    }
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
    pub ev_bb: Option<f64>,
    pub sd_bb: f64,
    pub nsd_bb: f64,
    pub net_cash: f64,
    pub ev_cash: Option<f64>,
    pub sd_cash: f64,
    pub nsd_cash: f64,
    pub net_chips: f64,
    pub ev_chips: Option<f64>,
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
    pub ev_bb: Option<f64>,
    pub sd_bb: f64,
    pub nsd_bb: f64,
    pub rake_bb: f64,
    pub splash_bb: f64,
    pub fees_bb: f64,
    pub net_cash: f64,
    pub ev_cash: Option<f64>,
    pub sd_cash: f64,
    pub nsd_cash: f64,
    pub rake_cash: f64,
    pub splash_cash: f64,
    pub fees_cash: f64,
    pub net_chips: f64,
    pub ev_chips: Option<f64>,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ev_backfill_pending: bool,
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
        compute_player_graph_sync_with_threshold(
            &db,
            subject,
            subject_label,
            subject_kind,
            &qf,
            max_points,
            &client_cancelled,
            STREAMING_NONPOOL_THRESHOLD_HANDS,
            t0,
        )
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

const STREAMING_NONPOOL_THRESHOLD_HANDS: u64 = 500_000;

fn estimated_nonpool_hands(db: &Database, subject: &Subject) -> ApiResult<u64> {
    if matches!(subject, Subject::AllPlayers | Subject::RoomFilter(_)) {
        return Ok(u64::MAX);
    }
    if db.is_summary_dirty() {
        return Ok(db.fast_live_hand_count());
    }
    match subject {
        Subject::SinglePlayer(pid) => db
            .get_player_summary(*pid)
            .map(|s| s.map(|r| r.hands).unwrap_or(0))
            .map_err(|e| ApiError::internal(format!("meta error: {e}"))),
        Subject::Cohort { player_ids, .. } => {
            if player_ids.len() > 256 {
                return Ok(db.fast_live_hand_count());
            }
            let mut sum = 0u64;
            for &pid in player_ids {
                let h = db
                    .get_player_summary(pid)
                    .map_err(|e| ApiError::internal(format!("meta error: {e}")))?
                    .map(|r| r.hands)
                    .unwrap_or(0);
                sum = sum.saturating_add(h);
            }
            Ok(sum)
        }
        Subject::Alias { members, .. } => {
            let mut uniq: HashSet<u64> = HashSet::with_capacity(members.len().min(256));
            for m in members {
                uniq.insert(m.player_id);
                if uniq.len() > 256 {
                    return Ok(db.fast_live_hand_count());
                }
            }
            let mut sum = 0u64;
            for pid in uniq {
                let h = db
                    .get_player_summary(pid)
                    .map_err(|e| ApiError::internal(format!("meta error: {e}")))?
                    .map(|r| r.hands)
                    .unwrap_or(0);
                sum = sum.saturating_add(h);
            }
            Ok(sum)
        }
        Subject::AllPlayers | Subject::RoomFilter(_) => Ok(u64::MAX),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_player_graph_sync_with_threshold(
    db: &Database,
    subject: Subject,
    subject_label: String,
    subject_kind: String,
    qf: &pd_stats::QueryFilter,
    max_points: usize,
    client_cancelled: &AtomicBool,
    streaming_nonpool_threshold: u64,
    t0: Instant,
) -> ApiResult<PlayerGraphResponse> {
        let scale = UNIT_SCALE as f64;
        let compiled_qf = qf.compile(&subject);
        let need_dec_stacks = !compiled_qf.decision_stack_filters.is_empty();
        let tombstoned = db.tombstoned_uploads();
        let has_tombstones = !tombstoned.is_empty();
        let cancel_cb = || client_cancelled.load(Ordering::Relaxed);
        let sm_ctx = pd_stats::resolve_export_stage_mystery_ctx(
            db,
            &subject,
            &compiled_qf,
            &tombstoned,
            Some(&cancel_cb),
        )
        .map_err(|e| match e {
            pd_stats::StatsError::Cancelled => ApiError::cancelled("player graph cancelled by client"),
            other => ApiError::internal(format!("stage/mystery context error: {other}")),
        })?;
        let need_events = need_dec_stacks || sm_ctx.has_stage_x();
        let is_pool_mode = matches!(&subject, Subject::AllPlayers | Subject::RoomFilter(_));
        let has_ev_overlays = db.has_live_ev_overlays();
        let ev_backfill_pending = db.has_ev_overlay_backfill_pending();
        let touches_mutable_flags = ((compiled_qf.hand_flags_all | compiled_qf.hand_flags_none)
            & pd_stats::CompiledFilter::EV_OVERLAY_MUTABLE_HAND_FLAGS)
            != 0;
        let apply_overlays = has_ev_overlays
            || (db.has_overlays() && (compiled_qf.only_with_hole_cards || touches_mutable_flags));
        let overlays = db.card_overlay_view();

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
        let use_streaming =
            is_pool_mode || estimated_nonpool_hands(db, &subject)? >= streaming_nonpool_threshold;

        fn resolve_graph_hand_events<'a>(
            seg: &'a pd_storage::SegmentReader,
            hand: &pd_model::HandRec,
            hand_local_idx: u32,
            is_v2: bool,
            cur_blk: &mut Option<(usize, u64, usize)>,
            ev_buf: &'a mut Vec<EventV2Rec>,
        ) -> ApiResult<&'a [EventV2Rec]> {
            if hand.event_count == 0 {
                return Ok(&[]);
            }
            if !is_v2 {
                return Ok(seg.try_hand_events_v1(hand)?);
            }
            let b_idx = seg.event_block_for_hand_idx(hand_local_idx);
            if cur_blk.is_none_or(|(b, _, _)| b != b_idx) {
                *cur_blk = seg
                    .read_event_block_into(b_idx, ev_buf)?
                    .map(|(_, _, base_off, len)| (b_idx, base_off, len));
            }
            if let Some((_, base_off, ev_len)) = *cur_blk {
                let s_off = hand.event_offset.saturating_sub(base_off) as usize;
                let e_off = s_off.saturating_add(hand.event_count as usize);
                Ok(ev_buf[..ev_len].get(s_off..e_off).unwrap_or(&[]))
            } else {
                Ok(&[])
            }
        }

        if use_streaming {
            // Bounded-RAM parallel streaming pool graph (100M+ hand safe!):
            // Precompiles filter ONCE, uses O(S) header fast-path + exact `matches_hand_header`,
            // applies card overlays, attributes per-seat rake/splash when seat-filtered, merges
            // overlapping chronological segment clusters, and uses adaptive min/max decimation so
            // finely-filtered pools NEVER collapse to 1–2 points!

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
                || compiled_qf.buyin_currency_mask != 0
                || sm_ctx.has_stage_x()
                || sm_ctx.has_mystery_phase()
                || compiled_qf.min_table_max.is_some()
                || compiled_qf.max_table_max.is_some()
                || compiled_qf.min_players.is_some()
                || compiled_qf.max_players.is_some()
                || need_events;
            let adaptive_decimation = !is_pool_mode || has_fine_filter;

            // Pass 1: count matching hands via O(1) segment-header fast-path ONLY for coarse pool queries
            let mut total_matching_hands: u64 = 0;
            if is_pool_mode && !has_fine_filter {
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
            let mut emit_every: u64 = if !is_pool_mode || has_fine_filter {
                1
            } else {
                (total_matching_hands / target_buckets).max(1)
            };

            let mut currency_counts: [u64; 16] = [0; 16];
            let mut total_hands: u64 = 0;
            let mut seat_hands: u64 = 0;
            let mut distinct_tournaments: HashSet<(u8, u64)> = HashSet::new();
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

            #[derive(Default, Clone, Copy)]
            struct HandAgg {
                seats: u32,
                rake_units: i64,
                net_units: i64,
                ev_units: i64,
                sd_units: i64,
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
                seat_tie: u8,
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

            // Shared bounded thread pool for parallel Zstd decompression & segment aggregation (honors RAYON_NUM_THREADS, keeps CPU <= 70%).
            static GRAPH_POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
            let graph_pool = GRAPH_POOL.get_or_init(|| {
                let env_threads = std::env::var("RAYON_NUM_THREADS")
                    .ok()
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .filter(|&n| n > 0)
                    .map(|n| n.clamp(1, 16));
                let threads = env_threads.unwrap_or_else(|| {
                    std::thread::available_parallelism()
                        .map(|n| ((n.get() * 2) / 3).clamp(4, 12))
                        .unwrap_or(4)
                });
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
                    if sm_ctx.has_stage_x() && !segments[si].has_tournament_hashes() {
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
                        ev_bb: (!ev_backfill_pending).then_some(0.0),
                        sd_bb: 0.0,
                        nsd_bb: 0.0,
                        net_cash: 0.0,
                        ev_cash: (!ev_backfill_pending).then_some(0.0),
                        sd_cash: 0.0,
                        nsd_cash: 0.0,
                        net_chips: 0.0,
                        ev_chips: (!ev_backfill_pending).then_some(0.0),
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
                    ev_bb: (!ev_backfill_pending).then_some(cum_ev_bb),
                    sd_bb: cum_sd_bb,
                    nsd_bb: cum_nsd_bb,
                    net_cash: cum_net_cash,
                    ev_cash: (!ev_backfill_pending).then_some(cum_ev_cash),
                    sd_cash: cum_sd_cash,
                    nsd_cash: cum_nsd_cash,
                    net_chips: cum_net_chips,
                    ev_chips: (!ev_backfill_pending).then_some(cum_ev_chips),
                    sd_chips: cum_sd_chips,
                    nsd_chips: cum_nsd_chips,
                };

                if emit_every == 1 {
                    points.push(pt);
                    if adaptive_decimation && points.len() > max_points * 2 {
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
                        if adaptive_decimation && points.len() > max_points * 2 {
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
                let t_hashes = seg.tournament_hashes_slice();
                if !is_pool_mode {
                    let mut deltas: Vec<OrderedHandDelta> = Vec::new();
                    let mut seg_pending: Vec<pd_model::PlayerHandRec> = Vec::new();
                    let mut push_nonpool_delta =
                        |hand: &pd_model::HandRec, rec: &pd_model::PlayerHandRec| {
                            let bb = hand.bb_units.max(1) as f64;
                            let net_bb = (rec.net_units as f64) / bb;
                            let ev_bb = (rec.ev_net_units as f64) / bb;
                            let rake_bb = (rec.rake_units as f64) / bb;
                            let net_cash = (rec.net_units as f64) / scale;
                            let ev_cash = (rec.ev_net_units as f64) / scale;
                            let rake_cash = (rec.rake_units as f64) / scale;
                            let net_splash_fee_units =
                                (-hand.splash_units) - (-hand.rake_units).max(0);
                            let splash_share = if net_splash_fee_units != 0 {
                                if hand.rake_units > 0 {
                                    (net_splash_fee_units as f64)
                                        * ((rec.rake_units.max(0) as f64) / (hand.rake_units as f64))
                                } else {
                                    (net_splash_fee_units as f64) / (hand.n_players.max(1) as f64)
                                }
                            } else {
                                0.0
                            };
                            let splash_bb = splash_share / bb;
                            let splash_cash = splash_share / scale;
                            let is_sd = (rec.preflop_flags & pf_flags::WENT_TO_SD) != 0;
                            let (sd_bb, nsd_bb) = if is_sd { (net_bb, 0.0) } else { (0.0, net_bb) };
                            let (sd_cash, nsd_cash) =
                                if is_sd { (net_cash, 0.0) } else { (0.0, net_cash) };
                            let tournament_hash = t_hashes
                                .and_then(|s| s.get(rec.hand_local_idx as usize).copied())
                                .unwrap_or(0);
                            let is_tourney = u8::from(
                                tournament_hash != 0
                                    || pd_model::GameFormat::from_u8(hand.format).is_tournament(),
                            );
                            deltas.push(OrderedHandDelta {
                                ts: hand.timestamp_utc,
                                uid: hand.hand_uid,
                                tournament_hash,
                                seats: 1,
                                room_id: hand.room_id,
                                is_tourney,
                                currency: hand.currency,
                                seat_tie: rec.seat_idx,
                                net_bb,
                                ev_bb,
                                sd_bb,
                                nsd_bb,
                                rake_bb,
                                splash_bb,
                                net_cash,
                                ev_cash,
                                sd_cash,
                                nsd_cash,
                                rake_cash,
                                splash_cash,
                            });
                        };
                    {
                        let mut visit_rec = |raw_rec: &pd_model::PlayerHandRec| {
                            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                return;
                            }
                            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                return;
                            };
                            match &subject {
                                Subject::SinglePlayer(pid) => {
                                    if raw_rec.player_id != *pid {
                                        return;
                                    }
                                }
                                Subject::Alias { .. } => {
                                    let ok = alias_map.as_ref().is_some_and(|m| {
                                        m.get(&raw_rec.player_id).is_some_and(|ranges| {
                                            ranges.iter().any(|&(lo, hi)| {
                                                lo.is_none_or(|l| hand.timestamp_utc >= l)
                                                    && hi.is_none_or(|h| hand.timestamp_utc <= h)
                                            })
                                        })
                                    });
                                    if !ok {
                                        return;
                                    }
                                }
                                Subject::Cohort { .. } => {
                                    if !cohort_set
                                        .as_ref()
                                        .is_some_and(|s| s.contains(&raw_rec.player_id))
                                    {
                                        return;
                                    }
                                }
                                Subject::AllPlayers | Subject::RoomFilter(_) => {}
                            }
                            let mut hand_buf = *hand;
                            let mut rec = *raw_rec;
                            if apply_overlays {
                                overlays.apply_hand(&mut hand_buf, &mut rec);
                            }
                            let eff_hand = if apply_overlays { &hand_buf } else { hand };
                            if !compiled_qf.matches_hand(eff_hand, &rec)
                                || !pd_stats::hand_passes_mystery_phase(
                                    &sm_ctx,
                                    seg,
                                    eff_hand,
                                    rec.hand_local_idx,
                                    &compiled_qf,
                                )
                            {
                                return;
                            }
                            if need_events {
                                seg_pending.push(rec);
                            } else {
                                push_nonpool_delta(eff_hand, &rec);
                            }
                        };
                        match &subject {
                            Subject::SinglePlayer(pid) => {
                                for rec in db.read_multi_player_hands_checked(
                                    seg,
                                    &[(*pid, None, None)],
                                    0,
                                    false,
                                    Some(client_cancelled),
                                    |_, _, _| true,
                                )? {
                                    visit_rec(&rec);
                                }
                            }
                            Subject::Cohort { player_ids, .. } if player_ids.len() <= 256 => {
                                let members: Vec<(u64, Option<i64>, Option<i64>)> =
                                    player_ids.iter().map(|&pid| (pid, None, None)).collect();
                                for rec in db.read_multi_player_hands_checked(
                                    seg,
                                    &members,
                                    0,
                                    false,
                                    Some(client_cancelled),
                                    |_, _, _| true,
                                )? {
                                    visit_rec(&rec);
                                }
                            }
                            Subject::Alias { .. }
                                if alias_map.as_ref().is_some_and(|m| m.len() <= 256) =>
                            {
                                if let Some(ref m) = alias_map {
                                    let members: Vec<(u64, Option<i64>, Option<i64>)> =
                                        m.keys().map(|&pid| (pid, None, None)).collect();
                                    for rec in db.read_multi_player_hands_checked(
                                        seg,
                                        &members,
                                        0,
                                        false,
                                        Some(client_cancelled),
                                        |_, _, _| true,
                                    )? {
                                        visit_rec(&rec);
                                    }
                                }
                            }
                            _ => {
                                db.validate_segment_all_player_rooms_and_recs(seg)?;
                                seg.for_each_player_block_serial_cancellable(
                                    Some(client_cancelled),
                                    |blk| {
                                        for rec in blk {
                                            visit_rec(rec);
                                        }
                                    },
                                )?;
                            }
                        }
                    }
                    if need_events && !seg_pending.is_empty() {
                        let is_v2 = seg.is_v2();
                        seg_pending.sort_unstable_by_key(|r| r.hand_local_idx);
                        let mut ev_buf: Vec<EventV2Rec> = Vec::new();
                        let mut cur_blk: Option<(usize, u64, usize)> = None;
                        for (pi, rec) in seg_pending.into_iter().enumerate() {
                            if (pi & 255) == 0 && client_cancelled.load(Ordering::Relaxed) {
                                return Err(ApiError::cancelled("player graph cancelled by client"));
                            }
                            let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                continue;
                            };
                            let mut hand_buf = *hand;
                            if apply_overlays && touches_mutable_flags {
                                overlays.apply_ev_to_hand_flags(&mut hand_buf);
                            }
                            let eff_hand = if apply_overlays && touches_mutable_flags {
                                &hand_buf
                            } else {
                                hand
                            };
                            let events = resolve_graph_hand_events(
                                seg,
                                eff_hand,
                                rec.hand_local_idx,
                                is_v2,
                                &mut cur_blk,
                                &mut ev_buf,
                            )?;
                            let dec_ok = !need_dec_stacks
                                || pd_stats::hand_matches_decision_stacks(
                                    eff_hand,
                                    &rec,
                                    events,
                                    &compiled_qf,
                                );
                            let stage_ok = !sm_ctx.has_stage_x()
                                || pd_stats::hand_passes_stage_x(
                                    &sm_ctx,
                                    seg,
                                    eff_hand,
                                    &rec,
                                    events,
                                    &compiled_qf,
                                );
                            if dec_ok && stage_ok {
                                push_nonpool_delta(eff_hand, &rec);
                            }
                        }
                    }
                    if !deltas
                        .windows(2)
                        .all(|w| (w[0].ts, w[0].uid, w[0].seat_tie) <= (w[1].ts, w[1].uid, w[1].seat_tie))
                    {
                        deltas.sort_unstable_by_key(|d| (d.ts, d.uid, d.seat_tie));
                    }
                    return Ok(deltas);
                }
                db.validate_segment_all_player_rooms_and_recs(seg)?;
                let mut aggs = vec![HandAgg::default(); hands.len()];
                let inv_scale = 1.0 / scale;
                let mut accum_rec = |rec: &pd_model::PlayerHandRec| {
                    let is_sd = (rec.preflop_flags & pf_flags::WENT_TO_SD) != 0;
                    let a = &mut aggs[rec.hand_local_idx as usize];
                    a.seats += 1;
                    a.rake_units = a.rake_units.saturating_add(rec.rake_units.max(0));
                    a.net_units = a.net_units.saturating_add(rec.net_units);
                    a.ev_units = a.ev_units.saturating_add(rec.ev_net_units);
                    if is_sd {
                        a.sd_units = a.sd_units.saturating_add(rec.net_units);
                    }
                };
                if need_events {
                    let is_v2 = seg.is_v2();
                    let mut pending: Vec<pd_model::PlayerHandRec> = Vec::new();
                    let mut corrupt_err: Option<ApiError> = None;
                    seg.for_each_player_block_serial_cancellable(Some(client_cancelled), |blk| {
                        if corrupt_err.is_some() {
                            return;
                        }
                        for raw_rec in blk {
                            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                continue;
                            }
                            let hidx = raw_rec.hand_local_idx as usize;
                            let Some(hand) = hands.get(hidx) else {
                                corrupt_err = Some(ApiError::internal(format!(
                                    "corrupt PlayerHandRec hand_local_idx {hidx} >= {} in segment {}",
                                    hands.len(),
                                    seg.segment_id()
                                )));
                                return;
                            };
                            let mut hand_buf = *hand;
                            let mut rec = *raw_rec;
                            if apply_overlays {
                                overlays.apply_hand(&mut hand_buf, &mut rec);
                            }
                            let eff_hand = if apply_overlays { &hand_buf } else { hand };
                            if compiled_qf.matches_hand(eff_hand, &rec)
                                && pd_stats::hand_passes_mystery_phase(
                                    &sm_ctx,
                                    seg,
                                    eff_hand,
                                    rec.hand_local_idx,
                                    &compiled_qf,
                                )
                            {
                                pending.push(rec);
                            }
                        }
                    })?;
                    if let Some(err) = corrupt_err {
                        return Err(err);
                    }
                    pending.sort_unstable_by_key(|r| r.hand_local_idx);
                    let mut ev_buf: Vec<EventV2Rec> = Vec::new();
                    let mut cur_blk: Option<(usize, u64, usize)> = None;
                    for (pi, rec) in pending.into_iter().enumerate() {
                        if (pi & 255) == 0 && client_cancelled.load(Ordering::Relaxed) {
                            return Err(ApiError::cancelled("player graph cancelled by client"));
                        }
                        let hand = &hands[rec.hand_local_idx as usize];
                        let mut hand_buf = *hand;
                        if apply_overlays && touches_mutable_flags {
                            overlays.apply_ev_to_hand_flags(&mut hand_buf);
                        }
                        let eff_hand = if apply_overlays && touches_mutable_flags {
                            &hand_buf
                        } else {
                            hand
                        };
                        let events = resolve_graph_hand_events(
                            seg,
                            eff_hand,
                            rec.hand_local_idx,
                            is_v2,
                            &mut cur_blk,
                            &mut ev_buf,
                        )?;
                        let dec_ok = !need_dec_stacks
                            || pd_stats::hand_matches_decision_stacks(
                                eff_hand,
                                &rec,
                                events,
                                &compiled_qf,
                            );
                        let stage_ok = !sm_ctx.has_stage_x()
                            || pd_stats::hand_passes_stage_x(
                                &sm_ctx,
                                seg,
                                eff_hand,
                                &rec,
                                events,
                                &compiled_qf,
                            );
                        if dec_ok && stage_ok {
                            accum_rec(&rec);
                        }
                    }
                } else {
                    let mut corrupt_err: Option<ApiError> = None;
                    seg.for_each_player_block_serial_cancellable(Some(client_cancelled), |blk| {
                        if corrupt_err.is_some() {
                            return;
                        }
                        for raw_rec in blk {
                            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                continue;
                            }
                            let hidx = raw_rec.hand_local_idx as usize;
                            let Some(hand) = hands.get(hidx) else {
                                corrupt_err = Some(ApiError::internal(format!(
                                    "corrupt PlayerHandRec hand_local_idx {hidx} >= {} in segment {}",
                                    hands.len(),
                                    seg.segment_id()
                                )));
                                return;
                            };
                            let mut hand_buf = *hand;
                            let mut rec = *raw_rec;
                            if apply_overlays {
                                overlays.apply_hand(&mut hand_buf, &mut rec);
                            }
                            let eff_hand = if apply_overlays { &hand_buf } else { hand };
                            if compiled_qf.matches_hand(eff_hand, &rec)
                                && pd_stats::hand_passes_mystery_phase(
                                    &sm_ctx,
                                    seg,
                                    eff_hand,
                                    rec.hand_local_idx,
                                    &compiled_qf,
                                )
                            {
                                accum_rec(&rec);
                            }
                        }
                    })?;
                    if let Some(err) = corrupt_err {
                        return Err(err);
                    }
                }
                let mut order: Vec<usize> = aggs
                    .iter()
                    .enumerate()
                    .filter_map(|(i, a)| if a.seats > 0 { Some(i) } else { None })
                    .collect();
                if !order
                    .windows(2)
                    .all(|w| (hands[w[0]].timestamp_utc, hands[w[0]].hand_uid) <= (hands[w[1]].timestamp_utc, hands[w[1]].hand_uid))
                {
                    order.sort_unstable_by_key(|&i| (hands[i].timestamp_utc, hands[i].hand_uid));
                }

                let mut deltas = Vec::with_capacity(order.len());
                for hidx in order {
                    let h = &hands[hidx];
                    let a = aggs[hidx];
                    let inv_bb = 1.0 / (h.bb_units.max(1) as f64);
                    let nsd_units = a.net_units.saturating_sub(a.sd_units);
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
                    let tournament_hash = t_hashes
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
                        seat_tie: 0,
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

            // Execute disjoint singleton runs in parallel chunks of 8; merge-sort overlapping clusters chronologically!
            struct GraphSpoolGuard {
                dir: Option<PathBuf>,
                temp_unique: bool,
            }
            impl Drop for GraphSpoolGuard {
                fn drop(&mut self) {
                    if let Some(ref d) = self.dir {
                        if self.temp_unique {
                            let _ = std::fs::remove_dir_all(d);
                        } else {
                            let _ = std::fs::remove_dir(d);
                        }
                    }
                }
            }
            let _graph_spool_guard = if clusters.iter().any(|c| c.len() > 1) {
                if !db.is_read_only() {
                    let d = db.path().join(".tmp_graph");
                    GraphSpoolGuard {
                        dir: std::fs::create_dir_all(&d).ok().map(|()| d),
                        temp_unique: false,
                    }
                } else {
                    let unique = format!(
                        "pd_graph_{}_{}",
                        std::process::id(),
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|x| x.as_nanos())
                            .unwrap_or(0)
                    );
                    let d = std::env::temp_dir().join(unique);
                    GraphSpoolGuard {
                        dir: std::fs::create_dir_all(&d).ok().map(|()| d),
                        temp_unique: true,
                    }
                }
            } else {
                GraphSpoolGuard {
                    dir: None,
                    temp_unique: false,
                }
            };
            let graph_spool_dir = _graph_spool_guard.dir.as_deref();
            let mut idx = 0usize;
            while idx < clusters.len() {
                if client_cancelled.load(Ordering::Relaxed) {
                    return Err(ApiError::cancelled("player graph cancelled by client"));
                }
                if clusters[idx].len() == 1 {
                    let mut run = Vec::with_capacity(8);
                    while idx < clusters.len() && clusters[idx].len() == 1 && run.len() < 8 {
                        run.push(clusters[idx][0]);
                        idx += 1;
                    }
                    let chunk_results: Vec<ApiResult<Vec<OrderedHandDelta>>> = graph_pool
                        .install(|| run.par_iter().map(|&si| eval_segment_deltas(si)).collect());
                    for seg_res in chunk_results {
                        let seg_res = seg_res?;
                        for block in seg_res.chunks(1024) {
                            if client_cancelled.load(Ordering::Relaxed) {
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
                    graph_merge::merge_cluster(
                        cluster,
                        |si| segments[si].header().n_hands,
                        800_000,
                        graph_spool_dir,
                        |batch| {
                            graph_pool.install(|| {
                                batch.par_iter().map(|&si| eval_segment_deltas(si)).collect()
                            })
                        },
                        |d| (d.ts, d.uid, d.seat_tie),
                        &mut push_delta,
                        client_cancelled,
                    )?;
                }
            }

            if (emit_every > 1 || points.len() > max_points) && total_hands > 0 {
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
                    ev_bb: (!ev_backfill_pending).then_some(cum_ev_bb),
                    sd_bb: cum_sd_bb,
                    nsd_bb: cum_nsd_bb,
                    net_cash: cum_net_cash,
                    ev_cash: (!ev_backfill_pending).then_some(cum_ev_cash),
                    sd_cash: cum_sd_cash,
                    nsd_cash: cum_nsd_cash,
                    net_chips: cum_net_chips,
                    ev_chips: (!ev_backfill_pending).then_some(cum_ev_chips),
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

            if !is_pool_mode && points.is_empty() {
                points.push(PlayerGraphPointDto {
                    hand_index: 0,
                    timestamp_utc: 0,
                    net_bb: 0.0,
                    ev_bb: (!ev_backfill_pending).then_some(0.0),
                    sd_bb: 0.0,
                    nsd_bb: 0.0,
                    net_cash: 0.0,
                    ev_cash: (!ev_backfill_pending).then_some(0.0),
                    sd_cash: 0.0,
                    nsd_cash: 0.0,
                    net_chips: 0.0,
                    ev_chips: (!ev_backfill_pending).then_some(0.0),
                    sd_chips: 0.0,
                    nsd_chips: 0.0,
                });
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

            let tournaments_count = distinct_tournaments.len() as u64;
            let cev_per_game = if ev_backfill_pending {
                None
            } else {
                (!is_pool_mode && tournaments_count > 0)
                    .then(|| cum_ev_chips / (tournaments_count as f64))
            };
            let net_chips_per_game =
                (!is_pool_mode && tournaments_count > 0).then(|| cum_net_chips / (tournaments_count as f64));

            return Ok(PlayerGraphResponse {
                subject_label,
                subject_kind,
                total_hands,
                seat_hands,
                tournaments_count,
                currency_symbol,
                eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
                net_bb: cum_net_bb,
                ev_bb: (!ev_backfill_pending).then_some(cum_ev_bb),
                sd_bb: cum_sd_bb,
                nsd_bb: cum_nsd_bb,
                rake_bb: cum_rake_bb,
                splash_bb: cum_splash_bb,
                fees_bb,
                net_cash: cum_net_cash,
                ev_cash: (!ev_backfill_pending).then_some(cum_ev_cash),
                sd_cash: cum_sd_cash,
                nsd_cash: cum_nsd_cash,
                rake_cash: cum_rake_cash,
                splash_cash: cum_splash_cash,
                fees_cash,
                net_chips: cum_net_chips,
                ev_chips: (!ev_backfill_pending).then_some(cum_ev_chips),
                sd_chips: cum_sd_chips,
                nsd_chips: cum_nsd_chips,
                bb_per_100: rate(cum_net_bb),
                ev_bb_per_100: if ev_backfill_pending { None } else { rate(cum_ev_bb) },
                sd_bb_per_100: rate(cum_sd_bb),
                nsd_bb_per_100: rate(cum_nsd_bb),
                chips_per_100: chips_rate(cum_net_chips),
                ev_chips_per_100: if ev_backfill_pending { None } else { chips_rate(cum_ev_chips) },
                sd_chips_per_100: chips_rate(cum_sd_chips),
                nsd_chips_per_100: chips_rate(cum_nsd_chips),
                cev_per_game,
                net_chips_per_game,
                ev_backfill_pending,
                points,
            });
        }

        // Single-player / Alias / Cohort chronological graph (small subjects <= threshold)
        struct RawPt {
            ts: i64,
            uid: u64,
            seat_tie: u8,
            net_bb: f64,
            ev_bb: f64,
            is_sd: bool,
            rake_bb: f64,
            splash_bb: f64,
            net_cash: f64,
            ev_cash: f64,
            rake_cash: f64,
            splash_cash: f64,
            is_tourney: bool,
        }

        let mut rows: Vec<RawPt> = Vec::new();
        let mut currency_counts: [u64; 16] = [0; 16];
        let mut distinct_tournaments: HashSet<(u8, u64)> = HashSet::new();

        for seg in db.segments() {
            if client_cancelled.load(Ordering::Relaxed) {
                return Err(ApiError::cancelled("player graph cancelled by client"));
            }
            let hdr = seg.header();
            if hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
                continue;
            }
            if !compiled_qf.segment_may_match(hdr) {
                continue;
            }
            if sm_ctx.has_stage_x() && !seg.has_tournament_hashes() {
                continue;
            }
            let hands = seg.hands();
            let t_hashes = seg.tournament_hashes_slice();
            let mut seg_pending: Vec<pd_model::PlayerHandRec> = Vec::new();
            let mut push_matched_rec = |hand: &pd_model::HandRec, rec: &pd_model::PlayerHandRec| {
                let bb = hand.bb_units.max(1) as f64;
                let net_bb = (rec.net_units as f64) / bb;
                let ev_bb = (rec.ev_net_units as f64) / bb;
                let rake_bb = (rec.rake_units as f64) / bb;
                let net_cash = (rec.net_units as f64) / scale;
                let ev_cash = (rec.ev_net_units as f64) / scale;
                let rake_cash = (rec.rake_units as f64) / scale;
                // Proportional player share of net splash fee/drop (works even on 0-rake hands!)
                let net_splash_fee_units = (-hand.splash_units) - (-hand.rake_units).max(0);
                let splash_share = if net_splash_fee_units != 0 {
                    if hand.rake_units > 0 {
                        (net_splash_fee_units as f64)
                            * ((rec.rake_units.max(0) as f64) / (hand.rake_units as f64))
                    } else {
                        (net_splash_fee_units as f64) / (hand.n_players.max(1) as f64)
                    }
                } else {
                    0.0
                };
                let splash_bb = splash_share / bb;
                let splash_cash = splash_share / scale;
                let is_sd = (rec.preflop_flags & pf_flags::WENT_TO_SD) != 0;

                let ci = (hand.currency as usize).min(15);
                currency_counts[ci] += 1;
                let thash = t_hashes
                    .and_then(|s| s.get(rec.hand_local_idx as usize).copied())
                    .unwrap_or(0);
                if thash != 0 {
                    distinct_tournaments.insert((hand.room_id, thash));
                }

                rows.push(RawPt {
                    ts: hand.timestamp_utc,
                    uid: hand.hand_uid,
                    seat_tie: rec.seat_idx,
                    net_bb,
                    ev_bb,
                    is_sd,
                    rake_bb,
                    splash_bb,
                    net_cash,
                    ev_cash,
                    rake_cash,
                    splash_cash,
                    is_tourney: thash != 0 || pd_model::GameFormat::from_u8(hand.format).is_tournament(),
                });
            };
            {
                let mut visit_rec = |raw_rec: &pd_model::PlayerHandRec| {
                    if db.is_upload_tombstoned(raw_rec.upload_id) {
                        return;
                    }
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        return;
                    };
                    match &subject {
                        Subject::SinglePlayer(pid) => {
                            if raw_rec.player_id != *pid {
                                return;
                            }
                        }
                        Subject::Alias { .. } => {
                            let ok = alias_map.as_ref().is_some_and(|m| {
                                m.get(&raw_rec.player_id).is_some_and(|ranges| {
                                    ranges.iter().any(|&(lo, hi)| {
                                        lo.is_none_or(|l| hand.timestamp_utc >= l)
                                            && hi.is_none_or(|h| hand.timestamp_utc <= h)
                                    })
                                })
                            });
                            if !ok {
                                return;
                            }
                        }
                        Subject::Cohort { .. } => {
                            if !cohort_set
                                .as_ref()
                                .is_some_and(|s| s.contains(&raw_rec.player_id))
                            {
                                return;
                            }
                        }
                        Subject::AllPlayers | Subject::RoomFilter(_) => {}
                    }
                    let mut hand_buf = *hand;
                    let mut rec = *raw_rec;
                    if apply_overlays {
                        overlays.apply_hand(&mut hand_buf, &mut rec);
                    }
                    let eff_hand = if apply_overlays { &hand_buf } else { hand };
                    if !compiled_qf.matches_hand(eff_hand, &rec)
                        || !pd_stats::hand_passes_mystery_phase(
                            &sm_ctx,
                            seg,
                            eff_hand,
                            rec.hand_local_idx,
                            &compiled_qf,
                        )
                    {
                        return;
                    }
                    if need_events {
                        seg_pending.push(rec);
                    } else {
                        push_matched_rec(eff_hand, &rec);
                    }
                };

                match &subject {
                    Subject::SinglePlayer(pid) => {
                        for rec in db.read_multi_player_hands_checked(
                            seg,
                            &[(*pid, None, None)],
                            0,
                            false,
                            Some(client_cancelled),
                            |_, _, _| true,
                        )? {
                            visit_rec(&rec);
                        }
                    }
                    Subject::Cohort { player_ids, .. } if player_ids.len() <= 32 => {
                        let members: Vec<(u64, Option<i64>, Option<i64>)> =
                            player_ids.iter().map(|&pid| (pid, None, None)).collect();
                        for rec in db.read_multi_player_hands_checked(
                            seg,
                            &members,
                            0,
                            false,
                            Some(client_cancelled),
                            |_, _, _| true,
                        )? {
                            visit_rec(&rec);
                        }
                    }
                    Subject::Alias { .. } if alias_map.as_ref().is_some_and(|m| m.len() <= 32) => {
                        if let Some(ref m) = alias_map {
                            let members: Vec<(u64, Option<i64>, Option<i64>)> =
                                m.keys().map(|&pid| (pid, None, None)).collect();
                            for rec in db.read_multi_player_hands_checked(
                                seg,
                                &members,
                                0,
                                false,
                                Some(client_cancelled),
                                |_, _, _| true,
                            )? {
                                visit_rec(&rec);
                            }
                        }
                    }
                    _ => {
                        db.validate_segment_csr_rooms(seg)?;
                        seg.for_each_player_block_serial_cancellable(
                            Some(client_cancelled),
                            |blk| {
                                for rec in blk {
                                    visit_rec(rec);
                                }
                            },
                        )?;
                    }
                }
            }
            if need_events && !seg_pending.is_empty() {
                let is_v2 = seg.is_v2();
                seg_pending.sort_unstable_by_key(|r| r.hand_local_idx);
                let mut ev_buf: Vec<EventV2Rec> = Vec::new();
                let mut cur_blk: Option<(usize, u64, usize)> = None;
                for (pi, rec) in seg_pending.into_iter().enumerate() {
                    if (pi & 255) == 0 && client_cancelled.load(Ordering::Relaxed) {
                        return Err(ApiError::cancelled("player graph cancelled by client"));
                    }
                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                        continue;
                    };
                    let mut hand_buf = *hand;
                    if apply_overlays && touches_mutable_flags {
                        overlays.apply_ev_to_hand_flags(&mut hand_buf);
                    }
                    let eff_hand = if apply_overlays && touches_mutable_flags {
                        &hand_buf
                    } else {
                        hand
                    };
                    let events = resolve_graph_hand_events(
                        seg,
                        eff_hand,
                        rec.hand_local_idx,
                        is_v2,
                        &mut cur_blk,
                        &mut ev_buf,
                    )?;
                    let dec_ok = !need_dec_stacks
                        || pd_stats::hand_matches_decision_stacks(
                            eff_hand,
                            &rec,
                            events,
                            &compiled_qf,
                        );
                    let stage_ok = !sm_ctx.has_stage_x()
                        || pd_stats::hand_passes_stage_x(
                            &sm_ctx,
                            seg,
                            eff_hand,
                            &rec,
                            events,
                            &compiled_qf,
                        );
                    if dec_ok && stage_ok {
                        push_matched_rec(eff_hand, &rec);
                    }
                }
            }
        }

        rows.sort_unstable_by(|a, b| {
            a.ts.cmp(&b.ts)
                .then_with(|| a.uid.cmp(&b.uid))
                .then_with(|| a.seat_tie.cmp(&b.seat_tie))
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
            ev_bb: (!ev_backfill_pending).then_some(0.0),
            sd_bb: 0.0,
            nsd_bb: 0.0,
            net_cash: 0.0,
            ev_cash: (!ev_backfill_pending).then_some(0.0),
            sd_cash: 0.0,
            nsd_cash: 0.0,
            net_chips: 0.0,
            ev_chips: (!ev_backfill_pending).then_some(0.0),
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
                ev_bb: (!ev_backfill_pending).then_some(cum_ev_bb),
                sd_bb: cum_sd_bb,
                nsd_bb: cum_nsd_bb,
                net_cash: cum_net_cash,
                ev_cash: (!ev_backfill_pending).then_some(cum_ev_cash),
                sd_cash: cum_sd_cash,
                nsd_cash: cum_nsd_cash,
                net_chips: cum_net_chips,
                ev_chips: (!ev_backfill_pending).then_some(cum_ev_chips),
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
                ev_bb: (!ev_backfill_pending).then_some(cum_ev_bb),
                sd_bb: cum_sd_bb,
                nsd_bb: cum_nsd_bb,
                net_cash: cum_net_cash,
                ev_cash: (!ev_backfill_pending).then_some(cum_ev_cash),
                sd_cash: cum_sd_cash,
                nsd_cash: cum_nsd_cash,
                net_chips: cum_net_chips,
                ev_chips: (!ev_backfill_pending).then_some(cum_ev_chips),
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
        let cev_per_game = if ev_backfill_pending {
            None
        } else {
            (tournaments_count > 0).then(|| cum_ev_chips / (tournaments_count as f64))
        };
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
            ev_bb: (!ev_backfill_pending).then_some(cum_ev_bb),
            sd_bb: cum_sd_bb,
            nsd_bb: cum_nsd_bb,
            rake_bb: cum_rake_bb,
            splash_bb: cum_splash_bb,
            fees_bb,
            net_cash: cum_net_cash,
            ev_cash: (!ev_backfill_pending).then_some(cum_ev_cash),
            sd_cash: cum_sd_cash,
            nsd_cash: cum_nsd_cash,
            rake_cash: cum_rake_cash,
            splash_cash: cum_splash_cash,
            fees_cash,
            net_chips: cum_net_chips,
            ev_chips: (!ev_backfill_pending).then_some(cum_ev_chips),
            sd_chips: cum_sd_chips,
            nsd_chips: cum_nsd_chips,
            bb_per_100: rate(cum_net_bb),
            ev_bb_per_100: if ev_backfill_pending { None } else { rate(cum_ev_bb) },
            sd_bb_per_100: rate(cum_sd_bb),
            nsd_bb_per_100: rate(cum_nsd_bb),
            chips_per_100: chips_rate(cum_net_chips),
            ev_chips_per_100: if ev_backfill_pending { None } else { chips_rate(cum_ev_chips) },
            sd_chips_per_100: chips_rate(cum_sd_chips),
            nsd_chips_per_100: chips_rate(cum_nsd_chips),
            cev_per_game,
            net_chips_per_game,
            ev_backfill_pending,
            points,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pd_equity::classify::enrich_hand;
    use pd_model::canonicalize_and_verify;
    use pd_parsers::parse_hand_auto;
    use pd_stats::query::AliasMember;

    #[test]
    fn p1_04_streaming_nonpool_graph_matches_in_memory_bit_for_bit() {
        let dir = std::env::temp_dir().join(format!("pd_p1_04_graph_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        let parse = |raw: &str| {
            let mut ch = canonicalize_and_verify(parse_hand_auto(raw).unwrap(), 1, 1).unwrap();
            enrich_hand(&mut ch);
            ch
        };
        // Segment 1 (later & overlapping timestamps + Cash + MTT with Alpha and Bravo in the same hand)
        let seg1 = vec![
            parse(
                "PokerStars Hand #201: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:02:00 UTC\n\
                 Table 'T1' 6-max Seat #1 is the button\n\
                 Seat 1: Alpha ($100.00 in chips)\n\
                 Seat 2: Bravo ($100.00 in chips)\n\
                 Alpha: posts small blind $0.50\n\
                 Bravo: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to Alpha [As Ks]\n\
                 Alpha: raises $2.00 to $3.00\n\
                 Bravo: calls $2.00\n\
                 *** FLOP *** [Ad 7c 2h]\n\
                 Bravo: checks\n\
                 Alpha: bets $4.00\n\
                 Bravo: folds\n\
                 Uncalled bet ($4.00) returned to Alpha\n\
                 Alpha collected $5.70 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $6.00 | Rake $0.30",
            ),
            parse(
                "PokerStars Hand #202: Tournament #901, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2026/12/01 10:04:00 UTC\n\
                 Table '901 1' 6-max Seat #1 is the button\n\
                 Seat 1: Alpha (5000 in chips)\n\
                 Seat 2: Charlie (5000 in chips)\n\
                 Alpha: posts small blind 50\n\
                 Charlie: posts big blind 100\n\
                 *** HOLE CARDS ***\n\
                 Dealt to Charlie [Qh Qs]\n\
                 Alpha: folds\n\
                 Uncalled bet (50) returned to Charlie\n\
                 Charlie collected 100 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot 100 | Rake 0",
            ),
        ];
        // Segment 2 (overlapping timestamps: 10:01:00 and 10:03:00!)
        let seg2 = vec![
            parse(
                "PokerStars Hand #203: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:01:00 UTC\n\
                 Table 'T2' 6-max Seat #1 is the button\n\
                 Seat 1: Bravo ($100.00 in chips)\n\
                 Seat 2: Alpha ($100.00 in chips)\n\
                 Bravo: posts small blind $0.50\n\
                 Alpha: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to Alpha [7d 7s]\n\
                 Bravo: raises $2.00 to $3.00\n\
                 Alpha: calls $2.00\n\
                 *** FLOP *** [7h 2d 3c]\n\
                 Alpha: checks\n\
                 Bravo: checks\n\
                 *** TURN *** [7h 2d 3c] [Kc]\n\
                 Alpha: checks\n\
                 Bravo: checks\n\
                 *** RIVER *** [7h 2d 3c Kc] [4s]\n\
                 Alpha: checks\n\
                 Bravo: checks\n\
                 *** SHOW DOWN ***\n\
                 Bravo: shows [Ah Qd] (high card Ace)\n\
                 Alpha: shows [7d 7s] (three of a kind, Sevens)\n\
                 Alpha collected $5.80 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $6.00 | Rake $0.20",
            ),
            parse(
                "PokerStars Hand #204: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:03:00 UTC\n\
                 Table 'T2' 6-max Seat #2 is the button\n\
                 Seat 1: Alpha ($100.00 in chips)\n\
                 Seat 2: Bravo ($100.00 in chips)\n\
                 Bravo: posts small blind $0.50\n\
                 Alpha: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to Bravo [Kd Ks]\n\
                 Bravo: folds\n\
                 Uncalled bet ($0.50) returned to Alpha\n\
                 Alpha collected $1.00 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $1.00 | Rake $0",
            ),
        ];
        db.ingest_hands("seg1.txt", seg1, vec![]).unwrap();
        db.ingest_hands("seg2.txt", seg2, vec![]).unwrap();

        let alpha = db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap();
        let bravo = db.resolve_player_id(Room::PokerStars, "Bravo").unwrap().unwrap();

        let subjects = vec![
            (
                "alias".to_string(),
                Subject::Alias {
                    name: "Duo".into(),
                    members: vec![
                        AliasMember {
                            player_id: alpha,
                            min_timestamp_utc: None,
                            max_timestamp_utc: None,
                        },
                        AliasMember {
                            player_id: bravo,
                            min_timestamp_utc: Some(1_764_583_260),
                            max_timestamp_utc: None,
                        },
                    ],
                },
            ),
            (
                "cohort".to_string(),
                Subject::Cohort {
                    name: Some("DuoCohort".into()),
                    player_ids: vec![alpha, bravo],
                },
            ),
        ];

        for (kind, subject) in subjects {
            let mut mem = compute_player_graph_sync_with_threshold(
                &db,
                subject.clone(),
                "Duo".into(),
                kind.clone(),
                &pd_stats::QueryFilter::new(),
                450,
                &AtomicBool::new(false),
                u64::MAX,
                Instant::now(),
            )
            .unwrap();
            let mut streamed = compute_player_graph_sync_with_threshold(
                &db,
                subject,
                "Duo".into(),
                kind.clone(),
                &pd_stats::QueryFilter::new(),
                450,
                &AtomicBool::new(false),
                1,
                Instant::now(),
            )
            .unwrap();
            mem.eval_ms = 0.0;
            streamed.eval_ms = 0.0;
            let mem_v = serde_json::to_value(&mem).unwrap();
            let streamed_v = serde_json::to_value(&streamed).unwrap();
            assert_eq!(
                streamed_v, mem_v,
                "streaming non-pool graph for {kind} must match in-memory bit-for-bit"
            );
        }

        // Verify CSR cohort path (<= 256) matches Pool seat totals AND > 256 fallback path bit-for-bit.
        let mut all_pids: Vec<u64> = db.list_all_player_ids().unwrap();
        all_pids.sort_unstable();
        let all_cohort = Subject::Cohort {
            name: Some("AllAsCohort".into()),
            player_ids: all_pids.clone(),
        };
        let mut padded_pids = all_pids;
        padded_pids.extend(900_000u64..900_260u64);
        let padded_cohort = Subject::Cohort {
            name: Some("AllAsCohort".into()),
            player_ids: padded_pids,
        };
        let mut cohort_g = compute_player_graph_sync_with_threshold(
            &db,
            all_cohort,
            "AllAsCohort".into(),
            "cohort".into(),
            &pd_stats::QueryFilter::new(),
            450,
            &AtomicBool::new(false),
            u64::MAX,
            Instant::now(),
        )
        .unwrap();
        let mut padded_g = compute_player_graph_sync_with_threshold(
            &db,
            padded_cohort,
            "AllAsCohort".into(),
            "cohort".into(),
            &pd_stats::QueryFilter::new(),
            450,
            &AtomicBool::new(false),
            u64::MAX,
            Instant::now(),
        )
        .unwrap();
        let pool_g = compute_player_graph_sync_with_threshold(
            &db,
            Subject::AllPlayers,
            "Pool".into(),
            "pool".into(),
            &pd_stats::QueryFilter::new(),
            450,
            &AtomicBool::new(false),
            u64::MAX,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(cohort_g.total_hands, pool_g.seat_hands);
        assert_eq!(cohort_g.seat_hands, pool_g.seat_hands);
        assert!((cohort_g.net_bb - pool_g.net_bb).abs() <= 1e-11);
        assert!((cohort_g.sd_bb - pool_g.sd_bb).abs() <= 1e-11);
        assert!((cohort_g.nsd_bb - pool_g.nsd_bb).abs() <= 1e-11);
        assert_eq!(cohort_g.tournaments_count, pool_g.tournaments_count);
        cohort_g.eval_ms = 0.0;
        padded_g.eval_ms = 0.0;
        assert_eq!(
            serde_json::to_value(&cohort_g).unwrap(),
            serde_json::to_value(&padded_g).unwrap(),
            "CSR cohort path (<= 256) must match > 256 fallback path bit-for-bit"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5109_alias_full_period_out_of_range_and_dynamic_bounds_parity() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5109_alias_fastpath_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        let mk = |hid: &str, dt: &str| {
            let raw = format!(
                "PokerStars Hand #{hid}: Hold'em No Limit ($0.50/$1.00 USD) - {dt} UTC\n\
                 Table 'T_Alias' 6-max Seat #1 is the button\n\
                 Seat 1: AliasHero ($100.00 in chips)\n\
                 Seat 2: AliasVillain ($100.00 in chips)\n\
                 AliasHero: posts small blind $0.50\n\
                 AliasVillain: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to AliasHero [As Ks]\n\
                 AliasHero: folds\n\
                 Uncalled bet ($0.50) returned to AliasVillain\n\
                 AliasVillain collected $1.00 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $1.00 | Rake $0.00"
            );
            let mut ch = canonicalize_and_verify(parse_hand_auto(&raw).unwrap(), 1, 1).unwrap();
            enrich_hand(&mut ch);
            ch
        };

        // Segment 1: 2 hands at t1, t2; Segment 2: 2 hands at t3, t4.
        let h1 = mk("910901", "2026/12/01 10:00:00");
        let h2 = mk("910902", "2026/12/01 10:05:00");
        let h3 = mk("910903", "2026/12/02 10:00:00");
        let h4 = mk("910904", "2026/12/02 10:10:00");
        let (t1, t2, t3, t4) = (
            h1.hand_rec.timestamp_utc,
            h2.hand_rec.timestamp_utc,
            h3.hand_rec.timestamp_utc,
            h4.hand_rec.timestamp_utc,
        );
        db.ingest_hands("seg1.txt", vec![h1, h2], vec![]).unwrap();
        db.ingest_hands("seg2.txt", vec![h3, h4], vec![]).unwrap();
        assert_eq!(db.segments().len(), 2);

        let pid = db
            .resolve_player_id(Room::PokerStars, "AliasHero")
            .unwrap()
            .unwrap();

        let eval_members = |db: &Database, ranges: &[(Option<i64>, Option<i64>)]| -> ApiResult<AliasDto> {
            let (has_summary_rows, allow_scan_fallback) = alias_summary_flags(Some(db))?;
            let full_period_bounds = alias_full_period_bounds(Some(db), has_summary_rows);
            let mut pid_cache = HashMap::new();
            let mut hands_cache = HashMap::new();
            let mut window_cache = HashMap::new();
            let mut csr_checked = false;
            let mut legacy_verify_pids = Vec::new();
            let members_val: Vec<serde_json::Value> = ranges
                .iter()
                .map(|&(lo, hi)| {
                    serde_json::json!({
                        "room_id": Room::PokerStars as u8,
                        "room": "PokerStars",
                        "name": "AliasHero",
                        "min_timestamp_utc": lo,
                        "max_timestamp_utc": hi,
                    })
                })
                .collect();
            let rec = AliasRecord {
                alias_id: 1,
                name: "TestAlias".into(),
                members_json: serde_json::to_string(&members_val).unwrap(),
                folder: String::new(),
                created_at: 0,
            };
            let dto = alias_record_to_dto_cached(
                Some(db),
                rec,
                has_summary_rows,
                allow_scan_fallback,
                full_period_bounds,
                &mut pid_cache,
                &mut hands_cache,
                &mut window_cache,
                &mut csr_checked,
                &mut legacy_verify_pids,
            )?;
            verify_legacy_full_period_csr_pids(db, &mut legacy_verify_pids)?;
            Ok(dto)
        };

        // 1) Exact full-period, wider, and one-sided bounds match exact scan AND preserve original timestamps.
        for &(lo, hi) in &[
            (Some(t1), Some(t4)),
            (Some(t1 - 10), Some(t4 + 10)),
            (Some(t1), None),
            (None, Some(t4)),
        ] {
            let dto = eval_members(&db, &[(lo, hi)]).unwrap();
            let expected = db.count_player_hands_in_time_window(pid, lo, hi).unwrap();
            assert_eq!(expected, 4);
            assert_eq!(dto.total_hands, expected);
            assert_eq!(dto.members[0].hands, Some(expected));
            assert_eq!(dto.members[0].min_timestamp_utc, lo);
            assert_eq!(dto.members[0].max_timestamp_utc, hi);
        }

        // 2) Out-of-range and inverted intervals return 0 while preserving original dates.
        for &(lo, hi) in &[
            (Some(t4 + 1), Some(t4 + 100)),
            (Some(t1 - 100), Some(t1 - 1)),
            (Some(t4), Some(t1)),
        ] {
            let dto = eval_members(&db, &[(lo, hi)]).unwrap();
            assert_eq!(dto.total_hands, 0);
            assert_eq!(dto.members[0].hands, Some(0));
            assert_eq!(dto.members[0].min_timestamp_utc, lo);
            assert_eq!(dto.members[0].max_timestamp_utc, hi);
        }

        // 3) Partial window [t1, t2] and adjacent full-cover union [t1, t2] + [t2 + 1, t4].
        let partial_dto = eval_members(&db, &[(Some(t1), Some(t2))]).unwrap();
        assert_eq!(partial_dto.total_hands, 2);
        assert_eq!(partial_dto.members[0].min_timestamp_utc, Some(t1));
        assert_eq!(partial_dto.members[0].max_timestamp_utc, Some(t2));

        let adjacent_dto =
            eval_members(&db, &[(Some(t1), Some(t2)), (Some(t2 + 1), Some(t4))]).unwrap();
        assert_eq!(adjacent_dto.total_hands, 4);

        // 4) After importing a 3rd segment at t5 > t4, [t1, t4] is no longer full period!
        let h5 = mk("910905", "2026/12/03 10:00:00");
        let t5 = h5.hand_rec.timestamp_utc;
        assert!(t5 > t4 && t3 > t2);
        let rc3 = db.ingest_hands("seg3.txt", vec![h5], vec![]).unwrap();
        let bounded_old = eval_members(&db, &[(Some(t1), Some(t4))]).unwrap();
        assert_eq!(bounded_old.total_hands, 4, "must exclude t5 after new import");
        let bounded_new = eval_members(&db, &[(Some(t1), Some(t5))]).unwrap();
        assert_eq!(bounded_new.total_hands, 5);

        // 5) After rollback_upload creates tombstones, alias_full_period_bounds returns None and excludes tombstoned upload.
        assert!(db.rollback_upload(rc3.upload_id).unwrap());
        assert!(!db.tombstoned_uploads().is_empty());
        assert!(alias_full_period_bounds(Some(&db), true).is_none());
        let post_rb = eval_members(&db, &[(Some(t1), Some(t5))]).unwrap();
        assert_eq!(post_rb.total_hands, 4);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
