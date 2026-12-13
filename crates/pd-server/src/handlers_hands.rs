use crate::dto::{
    currency_str, currency_symbol, format_utc_timestamp, game_format_str, game_type_display,
    game_type_str, street_str,
};
use crate::error::{ApiError, ApiResult};
use crate::handlers_players::{quick_stats_for_player_game_cancellable, PlayerQuickStats};
use crate::state::{AppState, CancelOnDrop};
use axum::extract::{Path as AxumPath, Query, State};
use axum::Json;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use pd_equity::classify::board_bits;
use pd_model::{
    ev_flags, hand_flags, pf_flags, ratio_bp, units_to_f64, ActionKind, CanonicalHand, Card,
    Currency, EventV2Rec, GameFormat, GameType, HandRec, PlayerHandRec, Position, Room, Street,
};
use pd_stats::canonical_table_position;
use pd_storage::{Database, HandBookmarkFolderRecord, HandBookmarkRecord, StoredHand};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Deserialize)]
pub struct GetHandQuery {
    pub target_player_id: Option<u64>,
    #[serde(default)]
    pub alias_id: Option<i64>,
}

#[derive(Serialize)]
pub struct HandFlagsDto {
    pub is_rit: bool,
    pub is_two_boards: bool,
    pub is_straddle: bool,
    pub is_bomb_pot: bool,
    pub is_pko: bool,
    pub has_allin_equity: bool,
    pub has_timings: bool,
}

#[derive(Serialize)]
pub struct SeatLiveStatsDto {
    pub hands: u64,
    pub vpip_pct: Option<f64>,
    pub pfr_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_type: Option<String>,
}

#[derive(Serialize)]
pub struct HandSeatDto {
    pub seat_idx: u8,
    pub seat_no: u8,
    pub player_id: u64,
    pub player_name: String,
    pub position: String,
    pub starting_stack: f64,
    pub starting_stack_bb: f64,
    pub bounty: f64,
    pub hole_cards: Vec<String>,
    pub net: f64,
    pub net_bb: f64,
    pub ev_net: f64,
    pub ev_net_bb: f64,
    pub ev_diff_bb: f64,
    pub went_to_sd: bool,
    pub won_at_sd: bool,
    pub won_any_pot: bool,
    pub is_hero: bool,
    pub is_target: bool,
    pub live_stats: SeatLiveStatsDto,
}

#[derive(Serialize)]
pub struct HandStepDto {
    pub step_index: usize,
    pub street: &'static str,
    pub actor_seat_idx: u8,
    pub actor_seat_no: u8,
    pub actor_name: String,
    pub actor_position: String,
    pub action: &'static str,
    pub action_color_kind: &'static str,
    pub action_num_on_street: u8,
    pub amount: f64,
    pub amount_bb: f64,
    pub total_street_bet: f64,
    pub total_street_bet_bb: f64,
    pub effective_amount: f64,
    pub pot_before: f64,
    pub pot_before_bb: f64,
    pub pot_after: f64,
    pub pot_after_bb: f64,
    pub street_initial_pot: f64,
    pub pot_pct: Option<f64>,
    pub own_stack_before: f64,
    pub own_stack_before_bb: f64,
    pub own_stack_after: f64,
    pub own_stack_after_bb: f64,
    pub eff_stack_at_decision: f64,
    pub eff_stack_at_decision_bb: f64,
    pub eff_stack_vpiped_bb: f64,
    pub actor_invested_before_bb: f64,
    pub time_ms: u32,
    pub is_allin: bool,
    pub is_strict_allin: bool,
    pub is_h2n_allin: bool,
    pub is_ip_all: bool,
    pub is_oop_all: bool,
    pub board_idx: u8,
    pub active_players_with_chips: u8,
    pub players_in_pot: u8,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlainStreetItemDto {
    CollapsedFolds {
        count: usize,
        positions: Vec<String>,
    },
    Action {
        step_index: usize,
        actor_position: String,
        actor_name: String,
        is_target: bool,
        action: &'static str,
        action_label: String,
        action_color_kind: &'static str,
        amount: f64,
        amount_bb: f64,
        pot_pct: Option<f64>,
        is_allin: bool,
    },
}

#[derive(Serialize)]
pub struct PlainStreetDto {
    pub street: &'static str,
    pub title: &'static str,
    pub players_count: u8,
    pub initial_pot: f64,
    pub initial_pot_bb: f64,
    pub board_cards: Vec<String>,
    pub items: Vec<PlainStreetItemDto>,
}

#[derive(Serialize)]
pub struct PlainWinnerDto {
    pub seat_no: u8,
    pub position: String,
    pub player_name: String,
    pub collected: f64,
    pub collected_bb: f64,
    pub board_idx: u8,
    pub hole_cards: Vec<String>,
}

#[derive(Serialize)]
pub struct PlainShowdownDto {
    pub seat_no: u8,
    pub position: String,
    pub player_name: String,
    pub hole_cards: Vec<String>,
    pub won_at_sd: bool,
    pub net: f64,
    pub net_bb: f64,
}

#[derive(Serialize)]
pub struct PlainAllinEvDto {
    pub seat_no: u8,
    pub position: String,
    pub player_name: String,
    pub net_bb: f64,
    pub ev_net_bb: f64,
    pub ev_diff_bb: f64,
}

#[derive(Serialize)]
pub struct PlainResultDto {
    pub total_pot: f64,
    pub total_pot_bb: f64,
    pub rake: f64,
    pub splash: f64,
    pub winners: Vec<PlainWinnerDto>,
    pub showdown: Vec<PlainShowdownDto>,
    pub allin_ev: Vec<PlainAllinEvDto>,
}

#[derive(Serialize)]
pub struct PlainViewDto {
    pub header_line: String,
    pub streets: Vec<PlainStreetDto>,
    pub result: PlainResultDto,
    pub plain_text: String,
}

#[derive(Serialize)]
pub struct HandDetailResponse {
    pub hand_uid: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_hand_id: Option<String>,
    pub room: String,
    pub game_type: &'static str,
    pub format: &'static str,
    pub currency: &'static str,
    pub currency_symbol: &'static str,
    pub timestamp_utc: i64,
    pub table_max: u8,
    pub n_players: u8,
    pub button_seat: u8,
    pub sb: f64,
    pub bb: f64,
    pub ante: f64,
    pub straddle: f64,
    pub buyin_cents: i32,
    pub bounty_pool_cents: i32,
    pub buyin_currency: &'static str,
    pub buyin_currency_symbol: &'static str,
    pub buyin_usd_cents: i32,
    pub buyin_known: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tournament_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tournament_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tournament_buyin_raw: Option<String>,
    pub tournament_level: i16,
    pub rake: f64,
    pub splash: f64,
    pub total_pot: f64,
    pub total_pot_bb: f64,
    pub flags: HandFlagsDto,
    pub boards: Vec<Vec<String>>,
    pub board_texture_labels: Vec<&'static str>,
    pub seats: Vec<HandSeatDto>,
    pub steps: Vec<HandStepDto>,
    pub plain_view: PlainViewDto,
    pub has_raw_text: bool,
    pub raw_text: Option<String>,
    pub export_hh: String,
}

fn action_slug_and_color(action: ActionKind, is_allin: bool) -> (&'static str, &'static str) {
    if is_allin && action.is_decision() {
        let slug = match action {
            ActionKind::Call => "call",
            ActionKind::Bet => "bet",
            ActionKind::Raise => "raise",
            ActionKind::AllIn => "allin",
            _ => "allin",
        };
        return (slug, "allin");
    }
    match action {
        ActionKind::Fold => ("fold", "fold"),
        ActionKind::Check => ("check", "check"),
        ActionKind::Call => ("call", "call"),
        ActionKind::Bet => ("bet", "bet_raise"),
        ActionKind::Raise => ("raise", "bet_raise"),
        ActionKind::AllIn => ("allin", "allin"),
        ActionKind::PostAnte => ("post_ante", "neutral"),
        ActionKind::PostSb => ("post_sb", "neutral"),
        ActionKind::PostBb => ("post_bb", "neutral"),
        ActionKind::PostDead => ("post_dead", "neutral"),
        ActionKind::PostStraddle => ("post_straddle", "neutral"),
        ActionKind::PostAutoAllin => ("post_auto_allin", "allin"),
        ActionKind::UncalledReturn => ("uncalled_return", "neutral"),
        ActionKind::Collect => ("collect", "neutral"),
        ActionKind::Show => ("show", "neutral"),
        ActionKind::Muck => ("muck", "neutral"),
        ActionKind::CashOut => ("cash_out", "neutral"),
        ActionKind::SplashDrop => ("splash_drop", "neutral"),
        ActionKind::ObserverEnter => ("observer_enter", "neutral"),
        ActionKind::ObserverSitDown => ("observer_sit_down", "neutral"),
        ActionKind::ObserverBuyin => ("observer_buyin", "neutral"),
        ActionKind::Unknown => ("unknown", "neutral"),
    }
}

fn board_texture_labels(bits: u32) -> Vec<&'static str> {
    let mut out = Vec::new();
    if (bits & board_bits::HAS_FLOP) == 0 {
        return out;
    }
    if (bits & board_bits::FLOP_MONOTONE) != 0 {
        out.push("Monotone");
    } else if (bits & board_bits::FLOP_TWO_TONE) != 0 {
        out.push("Two-Tone");
    } else if (bits & board_bits::FLOP_RAINBOW) != 0 {
        out.push("Rainbow");
    }
    if (bits & board_bits::FLOP_TRIPS) != 0 {
        out.push("Trips");
    } else if (bits & board_bits::FLOP_PAIRED) != 0 {
        out.push("Paired");
    }
    if (bits & board_bits::FLOP_ACE_HIGH) != 0 {
        out.push("Ace-High");
    } else if (bits & board_bits::FLOP_KING_HIGH) != 0 {
        out.push("King-High");
    } else if (bits & board_bits::FLOP_QUEEN_HIGH) != 0 {
        out.push("Queen-High");
    } else if (bits & board_bits::FLOP_JACK_TEN_HIGH) != 0 {
        out.push("J/T-High");
    } else if (bits & board_bits::FLOP_LOW) != 0 {
        out.push("Low");
    }
    if (bits & board_bits::FLOP_CONNECTED) != 0 {
        out.push("Connected");
    } else if (bits & board_bits::FLOP_SCATTERED) != 0 {
        out.push("Dry/Scattered");
    }
    if (bits & board_bits::TURN_FLUSH_COMPLETE) != 0 {
        out.push("Turn Flush");
    }
    if (bits & board_bits::RIVER_FLUSH_COMPLETE) != 0 {
        out.push("River Flush");
    }
    out
}

fn fmt_money(sym: &str, v: f64, is_chips: bool) -> String {
    if is_chips {
        if (v - v.round()).abs() < 1e-4 {
            format!("{:.0}", v)
        } else {
            format!("{:.2}", v)
        }
    } else {
        format!("{sym}{v:.2}")
    }
}

pub async fn get_hand(
    State(state): State<Arc<AppState>>,
    AxumPath(hand_uid): AxumPath<u64>,
    Query(query): Query<GetHandQuery>,
) -> ApiResult<Json<HandDetailResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let target_pid = query.target_player_id;
    let alias_id = query.alias_id;
    let client_cancelled = Arc::new(AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let state_cl = state.clone();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<HandDetailResponse> {
        let is_aborted = || client_cancelled.load(Ordering::Relaxed);
        if is_aborted() {
            return Err(ApiError::cancelled("hand detail cancelled by client"));
        }
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        if is_aborted() {
            return Err(ApiError::cancelled("hand detail cancelled by client"));
        }
        let stored = db
            .get_hand_by_uid(hand_uid)?
            .ok_or_else(|| ApiError::not_found(format!("hand {hand_uid} not found")))?;
        let eff_target_pid = if alias_id.is_some()
            || target_pid.is_some_and(|pid| !stored.players.iter().any(|p| p.player_id == pid))
        {
            crate::handlers_bulochka::resolve_target_player_for_hand(
                &state_cl,
                &db,
                &stored,
                target_pid,
                alias_id,
            )
        } else {
            target_pid
        };
        build_hand_detail_from_stored_with_cancel(&db, &stored, eff_target_pid, Some(&state_cl), &is_aborted)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

/// Builds full visual/plain replayer payload from a `.pddb` `StoredHand` using live DB stats.
pub(crate) fn build_hand_detail_from_stored(
    db: &Database,
    stored: &StoredHand,
    target_pid: Option<u64>,
) -> ApiResult<HandDetailResponse> {
    build_hand_detail_from_stored_with_state(db, stored, target_pid, None)
}

fn resolve_seat_quick_stats(
    db: &Database,
    player_id: u64,
    game_type: GameType,
    state: Option<&AppState>,
    db_sig: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> ApiResult<PlayerQuickStats> {
    if is_cancelled() {
        return Err(ApiError::cancelled("hand detail cancelled by client"));
    }
    if let Some(st) = state {
        let key = (db_sig.to_string(), player_id, game_type as u8);
        if let Ok(cache) = st.quick_stats_game_cache.lock() {
            if let Some(&cached) = cache.get(&key) {
                return Ok(cached);
            }
        }
        let computed = quick_stats_for_player_game_cancellable(db, player_id, game_type, is_cancelled)
            .ok_or_else(|| ApiError::cancelled("hand detail cancelled by client"))?;
        if let Ok(mut cache) = st.quick_stats_game_cache.lock() {
            if cache.len() >= 8_192 {
                cache.clear();
            }
            cache.insert(key, computed);
        }
        Ok(computed)
    } else {
        quick_stats_for_player_game_cancellable(db, player_id, game_type, is_cancelled)
            .ok_or_else(|| ApiError::cancelled("hand detail cancelled by client"))
    }
}

pub(crate) fn build_hand_detail_from_stored_with_state(
    db: &Database,
    stored: &StoredHand,
    target_pid: Option<u64>,
    state: Option<&AppState>,
) -> ApiResult<HandDetailResponse> {
    build_hand_detail_from_stored_with_cancel(db, stored, target_pid, state, &|| false)
}

fn build_hand_detail_from_stored_with_cancel(
    db: &Database,
    stored: &StoredHand,
    target_pid: Option<u64>,
    state: Option<&AppState>,
    is_cancelled: &dyn Fn() -> bool,
) -> ApiResult<HandDetailResponse> {
    if is_cancelled() {
        return Err(ApiError::cancelled("hand detail cancelled by client"));
    }
    let mut sorted_players = stored.players.clone();
    sorted_players.sort_by_key(|p| p.seat_idx);
    let gt = GameType::from_u8(stored.hand.game_type);
    let gt_label = game_type_display(gt).to_string();
    let db_sig = if state.is_some() {
        db.db_snapshot_sig()
    } else {
        String::new()
    };
    let pids: Vec<u64> = sorted_players.iter().map(|p| p.player_id).collect();
    let names_map = db.player_names_batch(&pids);

    let mut resolved_players = Vec::with_capacity(sorted_players.len());
    for p in sorted_players {
        if is_cancelled() {
            return Err(ApiError::cancelled("hand detail cancelled by client"));
        }
        let live = resolve_seat_quick_stats(db, p.player_id, gt, state, &db_sig, is_cancelled)?;
        let name = names_map
            .get(&p.player_id)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| format!("Seat {}", p.seat_no));
        let stats = SeatLiveStatsDto {
            hands: live.hands,
            vpip_pct: live.vpip_pct(),
            pfr_pct: live.pfr_pct(),
            game_type: Some(gt_label.clone()),
        };
        resolved_players.push((p, name, stats));
    }

    let export_hh = build_export_hh(db, stored, target_pid);
    build_hand_detail_core(
        &stored.hand,
        &stored.events,
        resolved_players,
        stored.raw_text.clone(),
        export_hh,
        target_pid,
        None,
    )
}

/// Builds full visual/plain replayer payload directly from a parsed `CanonicalHand`
/// without requiring any open `.pddb` database (used by global Vychitka Cabinet playback).
pub(crate) fn build_hand_detail_from_canonical(
    ch: &CanonicalHand,
    target_nick: Option<&str>,
) -> ApiResult<HandDetailResponse> {
    let mut sorted_players = ch.players.clone();
    sorted_players.sort_by_key(|p| p.rec.seat_idx);

    let resolved_players = sorted_players
        .into_iter()
        .map(|p| {
            let stats = SeatLiveStatsDto {
                hands: 0,
                vpip_pct: None,
                pfr_pct: None,
                game_type: None,
            };
            (p.rec, p.player_name, stats)
        })
        .collect();

    build_hand_detail_core(
        &ch.hand_rec,
        &ch.events,
        resolved_players,
        ch.raw_text.clone(),
        ch.raw_text.clone(),
        None,
        target_nick,
    )
}

fn build_hand_detail_core(
    h: &HandRec,
    events: &[EventV2Rec],
    resolved_players: Vec<(PlayerHandRec, String, SeatLiveStatsDto)>,
    raw_text: String,
    export_hh: String,
    target_pid: Option<u64>,
    target_nick: Option<&str>,
) -> ApiResult<HandDetailResponse> {
    let room = Room::from_u8(h.room_id);
    let game_type = GameType::from_u8(h.game_type);
    let format = GameFormat::from_u8(h.format);
    let currency = Currency::from_u8(h.currency);
    let sym = currency_symbol(currency);
    let is_chips = currency == Currency::Chips || format.is_tournament();
    let bb_units = h.bb_units.max(1);
    let bb_f = bb_units as f64;
    let sb = units_to_f64(h.sb_units);
    let bb = units_to_f64(h.bb_units);
    let ante = units_to_f64(h.ante_units);
    let straddle = units_to_f64(h.straddle_units);
    let rake = units_to_f64(h.rake_units);
    let splash = units_to_f64(h.splash_units);

    // Extract boards (1..3 for RIT / 2x BOARD)
    let mut boards: Vec<Vec<String>> = Vec::new();
    let n_boards = (h.num_boards as usize).min(3);
    for b_idx in 0..n_boards {
        let len = (h.board_lens[b_idx] as usize).min(5);
        let mut cards = Vec::with_capacity(len);
        for k in 0..len {
            let c = Card(h.boards[b_idx * 5 + k]);
            if c.is_valid() {
                cards.push(c.to_string());
            }
        }
        if !cards.is_empty() {
            boards.push(cards);
        }
    }

    let mut seat_by_idx: HashMap<u8, usize> = HashMap::new();
    let mut seats: Vec<HandSeatDto> = Vec::with_capacity(resolved_players.len());
    let mut has_explicit_target = false;
    let target_nick_trimmed = target_nick.map(str::trim).filter(|s| !s.is_empty());

    for (p, name, live_stats) in resolved_players {
        let pos = Position::from_u8(canonical_table_position(h, &p));
        let mut hole_cards = Vec::with_capacity(p.hole_len as usize);
        for i in 0..(p.hole_len as usize).min(6) {
            let c = Card(p.hole_cards[i]);
            if c.is_valid() {
                hole_cards.push(c.to_string());
            }
        }
        let is_hero = (p.preflop_flags & pf_flags::IS_HERO) != 0;
        let is_target = target_pid.is_some_and(|tid| tid == p.player_id)
            || target_nick_trimmed.is_some_and(|tn| name.eq_ignore_ascii_case(tn));
        if is_target {
            has_explicit_target = true;
        }
        let net_bb = (p.net_units as f64) / bb_f;
        let ev_net_bb = (p.ev_net_units as f64) / bb_f;
        let idx = seats.len();
        seat_by_idx.insert(p.seat_idx, idx);
        seats.push(HandSeatDto {
            seat_idx: p.seat_idx,
            seat_no: p.seat_no,
            player_id: p.player_id,
            player_name: name,
            position: pos.as_str().to_string(),
            starting_stack: units_to_f64(p.starting_stack),
            starting_stack_bb: (p.starting_stack as f64) / bb_f,
            bounty: units_to_f64(p.bounty_units),
            hole_cards,
            net: units_to_f64(p.net_units),
            net_bb,
            ev_net: units_to_f64(p.ev_net_units),
            ev_net_bb,
            ev_diff_bb: ev_net_bb - net_bb,
            went_to_sd: (p.preflop_flags & pf_flags::WENT_TO_SD) != 0,
            won_at_sd: (p.preflop_flags & pf_flags::WON_AT_SD) != 0,
            won_any_pot: (p.preflop_flags & pf_flags::WON_ANY_POT) != 0,
            is_hero,
            is_target,
            live_stats,
        });
    }
    if !has_explicit_target {
        if let Some(hero) = seats.iter_mut().find(|s| s.is_hero) {
            hero.is_target = true;
        }
    }

    // Build EventV2 replay steps with explicit street-deal frames (`deal_flop` / `deal_turn` / `deal_river`)
    // BEFORE the first action of each postflop street so stepping Next reveals the new board card(s) first!
    let mut steps: Vec<HandStepDto> = Vec::with_capacity(events.len() + 3);
    let mut total_collected_units: i64 = 0;
    let mut max_pot_units: i64 = 0;
    let mut winners: Vec<PlainWinnerDto> = Vec::new();
    let primary_board_len = boards.first().map_or(0usize, Vec::len);
    let mut emitted_deals = [false; 4]; // [_, flop, turn, river]
    let mut running_pot_units: i64 = h.splash_units.max(0);
    let mut last_players_in_pot: u8 = h.n_players;
    let mut last_active_with_chips: u8 = h.n_players;
    let mut payout_stack_by_seat: HashMap<u8, i64> = HashMap::new();

    let push_deal_step = |steps: &mut Vec<HandStepDto>,
                          st: Street,
                          pot_units: i64,
                          eff_stack_units: i64,
                          active_chips: u8,
                          players_in: u8| {
        let deal_action = match st {
            Street::Flop => "deal_flop",
            Street::Turn => "deal_turn",
            Street::River => "deal_river",
            _ => return,
        };
        let idx = steps.len();
        let pot_f = units_to_f64(pot_units);
        let pot_bb_f = (pot_units as f64) / bb_f;
        steps.push(HandStepDto {
            step_index: idx,
            street: street_str(st),
            actor_seat_idx: 0xFF,
            actor_seat_no: 0,
            actor_name: String::new(),
            actor_position: String::new(),
            action: deal_action,
            action_color_kind: "neutral",
            action_num_on_street: 0,
            amount: 0.0,
            amount_bb: 0.0,
            total_street_bet: 0.0,
            total_street_bet_bb: 0.0,
            effective_amount: 0.0,
            pot_before: pot_f,
            pot_before_bb: pot_bb_f,
            pot_after: pot_f,
            pot_after_bb: pot_bb_f,
            street_initial_pot: pot_f,
            pot_pct: None,
            own_stack_before: 0.0,
            own_stack_before_bb: 0.0,
            own_stack_after: 0.0,
            own_stack_after_bb: 0.0,
            eff_stack_at_decision: units_to_f64(eff_stack_units),
            eff_stack_at_decision_bb: (eff_stack_units as f64) / bb_f,
            eff_stack_vpiped_bb: 0.0,
            actor_invested_before_bb: 0.0,
            time_ms: 0,
            is_allin: false,
            is_strict_allin: false,
            is_h2n_allin: false,
            is_ip_all: false,
            is_oop_all: false,
            board_idx: 0,
            active_players_with_chips: active_chips,
            players_in_pot: players_in,
        });
    };

    for ev in events {
        let street = Street::from_u8(ev.street);
        let action = ActionKind::from_u8(ev.action);

        // Emit any preceding postflop street-deal steps cleanly (handles normal streets AND all-in runouts!)
        let target_deal_max: usize = match street {
            Street::Flop => 1,
            Street::Turn => 2,
            Street::River => 3,
            Street::Showdown => {
                if primary_board_len >= 5 {
                    3
                } else if primary_board_len >= 4 {
                    2
                } else if primary_board_len >= 3 {
                    1
                } else {
                    0
                }
            }
            _ => 0,
        };
        for s_idx in 1..=target_deal_max {
            let need_cards = match s_idx {
                1 => 3,
                2 => 4,
                _ => 5,
            };
            if !emitted_deals[s_idx] && primary_board_len >= need_cards {
                emitted_deals[s_idx] = true;
                let deal_st = match s_idx {
                    1 => Street::Flop,
                    2 => Street::Turn,
                    _ => Street::River,
                };
                let is_this_street = deal_st == street;
                let deal_pot = if is_this_street && ev.street_initial_pot > 0 {
                    ev.street_initial_pot
                } else if is_this_street && ev.pot_before > 0 {
                    ev.pot_before
                } else {
                    running_pot_units
                };
                let deal_eff = if is_this_street {
                    ev.eff_stack_at_decision
                } else {
                    0
                };
                let deal_active = if is_this_street {
                    ev.active_players_with_chips
                } else {
                    last_active_with_chips
                };
                let deal_players = if is_this_street {
                    ev.players_in_pot
                } else {
                    last_players_in_pot
                };
                push_deal_step(
                    &mut steps,
                    deal_st,
                    deal_pot,
                    deal_eff,
                    deal_active,
                    deal_players,
                );
            }
        }

        let is_strict_allin = (ev.flags & ev_flags::STRICT_ALLIN) != 0;
        let is_h2n_allin = (ev.flags & ev_flags::H2N_ALLIN_15BB) != 0;
        let is_allin = is_strict_allin || action == ActionKind::AllIn;
        let (action_slug, action_color_kind) = action_slug_and_color(action, is_allin);

        let (actor_seat_no, actor_name, actor_position) = seat_by_idx
            .get(&ev.actor_seat)
            .map(|&idx| {
                let s = &seats[idx];
                (s.seat_no, s.player_name.clone(), s.position.clone())
            })
            .unwrap_or((ev.actor_seat, format!("Seat {}", ev.actor_seat), "UNK".into()));

        let eff_board_idx = if boards.len() <= 1 { 0 } else { ev.board_idx };
        let pot_after_units = match action {
            ActionKind::UncalledReturn => (ev.pot_before - ev.amount).max(0),
            ActionKind::Collect | ActionKind::CashOut => {
                total_collected_units += ev.amount;
                let col = units_to_f64(ev.amount);
                let col_bb = (ev.amount as f64) / bb_f;
                if let Some(existing) = winners
                    .iter_mut()
                    .find(|w| w.seat_no == actor_seat_no && w.board_idx == eff_board_idx)
                {
                    existing.collected += col;
                    existing.collected_bb += col_bb;
                } else {
                    let hole_cards = seat_by_idx
                        .get(&ev.actor_seat)
                        .map(|&idx| seats[idx].hole_cards.clone())
                        .unwrap_or_default();
                    winners.push(PlainWinnerDto {
                        seat_no: actor_seat_no,
                        position: actor_position.clone(),
                        player_name: actor_name.clone(),
                        collected: col,
                        collected_bb: col_bb,
                        board_idx: eff_board_idx,
                        hole_cards,
                    });
                }
                ev.pot_before
            }
            ActionKind::Show
            | ActionKind::Muck
            | ActionKind::Fold
            | ActionKind::Check
            | ActionKind::SplashDrop
            | ActionKind::ObserverEnter
            | ActionKind::ObserverSitDown
            | ActionKind::ObserverBuyin
            | ActionKind::Unknown => ev.pot_before,
            _ => ev.pot_before + ev.amount,
        };
        running_pot_units = pot_after_units;
        if ev.players_in_pot > 0 {
            last_players_in_pot = if action == ActionKind::Fold {
                ev.players_in_pot.saturating_sub(1)
            } else {
                ev.players_in_pot
            };
        }
        last_active_with_chips = if action == ActionKind::Fold {
            ev.active_players_with_chips.saturating_sub(1)
        } else {
            ev.active_players_with_chips
        };
        if pot_after_units > max_pot_units {
            max_pot_units = pot_after_units;
        }

        let (eff_own_stack_before_units, own_stack_after_units) = match action {
            ActionKind::UncalledReturn | ActionKind::Collect | ActionKind::CashOut => {
                let before = match payout_stack_by_seat.get(&ev.actor_seat) {
                    Some(&prev_after) => ev.own_stack_before.max(prev_after),
                    None => ev.own_stack_before,
                };
                let after = before + ev.amount;
                payout_stack_by_seat.insert(ev.actor_seat, after);
                (before, after)
            }
            ActionKind::Fold
            | ActionKind::Check
            | ActionKind::Show
            | ActionKind::Muck
            | ActionKind::SplashDrop
            | ActionKind::ObserverEnter
            | ActionKind::ObserverSitDown
            | ActionKind::ObserverBuyin
            | ActionKind::Unknown => (ev.own_stack_before, ev.own_stack_before),
            _ => {
                payout_stack_by_seat.remove(&ev.actor_seat);
                (ev.own_stack_before, (ev.own_stack_before - ev.amount).max(0))
            }
        };

        let pot_pct = if matches!(action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
            && ev.pot_before > 0
        {
            let eff = if ev.effective_amount > 0 {
                ev.effective_amount
            } else {
                ev.amount
            };
            ratio_bp(eff, ev.pot_before).map(|bp| (bp as f64) / 100.0)
        } else {
            None
        };

        let step_index = steps.len();
        steps.push(HandStepDto {
            step_index,
            street: street_str(street),
            actor_seat_idx: ev.actor_seat,
            actor_seat_no,
            actor_name,
            actor_position,
            action: action_slug,
            action_color_kind,
            action_num_on_street: ev.action_num_on_street,
            amount: units_to_f64(ev.amount),
            amount_bb: (ev.amount as f64) / bb_f,
            total_street_bet: units_to_f64(ev.total_street_bet),
            total_street_bet_bb: (ev.total_street_bet as f64) / bb_f,
            effective_amount: units_to_f64(ev.effective_amount),
            pot_before: units_to_f64(ev.pot_before),
            pot_before_bb: (ev.pot_before as f64) / bb_f,
            pot_after: units_to_f64(pot_after_units),
            pot_after_bb: (pot_after_units as f64) / bb_f,
            street_initial_pot: units_to_f64(ev.street_initial_pot),
            pot_pct,
            own_stack_before: units_to_f64(eff_own_stack_before_units),
            own_stack_before_bb: (eff_own_stack_before_units as f64) / bb_f,
            own_stack_after: units_to_f64(own_stack_after_units),
            own_stack_after_bb: (own_stack_after_units as f64) / bb_f,
            eff_stack_at_decision: units_to_f64(ev.eff_stack_at_decision),
            eff_stack_at_decision_bb: (ev.eff_stack_at_decision as f64) / bb_f,
            eff_stack_vpiped_bb: (ev.eff_stack_vpiped as f64) / bb_f,
            actor_invested_before_bb: (ev.actor_invested_before as f64) / bb_f,
            time_ms: ev.time_ms,
            is_allin,
            is_strict_allin,
            is_h2n_allin,
            is_ip_all: (ev.flags & ev_flags::IS_IP_ALL) != 0,
            is_oop_all: (ev.flags & ev_flags::IS_OOP_ALL) != 0,
            board_idx: eff_board_idx,
            active_players_with_chips: ev.active_players_with_chips,
            players_in_pot: ev.players_in_pot,
        });
    }

    let splash_fee_units = (-h.splash_units).max(0);
    let settled_pot_units = total_collected_units + h.rake_units + splash_fee_units;
    let total_pot_units = if settled_pot_units > 0 {
        settled_pot_units
    } else {
        max_pot_units
    };
    let total_pot = units_to_f64(total_pot_units);
    let total_pot_bb = (total_pot_units as f64) / bb_f;

    // Build H2N Plain Hand View sections (collapsing non-target consecutive folds into "N folds")
    let blinds_str = if h.ante_units > 0 {
        format!(
            "{}/{} (ante {})",
            fmt_money(sym, sb, is_chips),
            fmt_money(sym, bb, is_chips),
            fmt_money(sym, ante, is_chips),
        )
    } else {
        format!(
            "{}/{}",
            fmt_money(sym, sb, is_chips),
            fmt_money(sym, bb, is_chips)
        )
    };
    let header_line = format!(
        "{} {} · {} Players · {} · {}",
        blinds_str,
        game_type_display(game_type),
        h.n_players,
        format_utc_timestamp(h.timestamp_utc),
        room.as_str()
    );

    let primary_board = boards.first().cloned().unwrap_or_default();
    let street_defs: [(Street, &'static str, usize); 4] = [
        (Street::Preflop, "PREFLOP", 0),
        (Street::Flop, "FLOP", 3),
        (Street::Turn, "TURN", 4),
        (Street::River, "RIVER", 5),
    ];

    let mut plain_streets: Vec<PlainStreetDto> = Vec::new();
    for (st, title, board_n) in street_defs {
        let st_slug = street_str(st);
        let decision_steps: Vec<&HandStepDto> = steps
            .iter()
            .filter(|s| {
                s.street == st_slug
                    && matches!(s.action, "fold" | "check" | "call" | "bet" | "raise" | "allin")
            })
            .collect();
        let has_board = board_n > 0 && primary_board.len() >= board_n;
        if decision_steps.is_empty() && !has_board {
            continue;
        }

        let (players_count, init_pot, init_pot_bb) = decision_steps
            .first()
            .map(|first| {
                let ip = if st == Street::Preflop {
                    first.pot_before
                } else {
                    first.street_initial_pot
                };
                (first.players_in_pot.max(2), ip, ip / bb.max(1e-9))
            })
            .unwrap_or((last_players_in_pot.max(2), total_pot, total_pot_bb));

        let board_cards = if board_n == 0 {
            vec![]
        } else {
            primary_board.iter().take(board_n).cloned().collect()
        };

        let mut items: Vec<PlainStreetItemDto> = Vec::new();
        let mut fold_run: Vec<String> = Vec::new();
        let flush_folds = |fold_run: &mut Vec<String>, items: &mut Vec<PlainStreetItemDto>| {
            if fold_run.is_empty() {
                return;
            }
            let positions = std::mem::take(fold_run);
            let count = positions.len();
            items.push(PlainStreetItemDto::CollapsedFolds { count, positions });
        };

        for s in decision_steps {
            let is_target = seat_by_idx
                .get(&s.actor_seat_idx)
                .is_some_and(|&idx| seats[idx].is_target);
            if s.action == "fold" && !is_target {
                fold_run.push(s.actor_position.clone());
                continue;
            }
            flush_folds(&mut fold_run, &mut items);

            let action_label = match s.action {
                "fold" => "Folds".to_string(),
                "check" => "Checks".to_string(),
                "call" => format!(
                    "Calls {} ({:.1}bb){}",
                    fmt_money(sym, s.amount, is_chips),
                    s.amount_bb,
                    if s.is_allin { " [All-in]" } else { "" }
                ),
                "bet" => format!(
                    "Bets {} ({:.1}bb){}{}",
                    fmt_money(sym, s.amount, is_chips),
                    s.amount_bb,
                    s.pot_pct.map(|p| format!(" [{p:.0}%]")).unwrap_or_default(),
                    if s.is_allin { " [All-in]" } else { "" }
                ),
                "raise" => format!(
                    "Raises to {} ({:.1}bb){}{}",
                    fmt_money(sym, s.total_street_bet, is_chips),
                    s.total_street_bet_bb,
                    s.pot_pct.map(|p| format!(" [{p:.0}%]")).unwrap_or_default(),
                    if s.is_allin { " [All-in]" } else { "" }
                ),
                "allin" => format!(
                    "All-in {} ({:.1}bb)",
                    fmt_money(sym, s.total_street_bet.max(s.amount), is_chips),
                    s.total_street_bet_bb.max(s.amount_bb)
                ),
                other => other.to_string(),
            };

            let (disp_amount, disp_amount_bb) =
                if matches!(s.action, "raise" | "allin") && s.total_street_bet > 0.0 {
                    (s.total_street_bet, s.total_street_bet_bb)
                } else {
                    (s.amount, s.amount_bb)
                };

            items.push(PlainStreetItemDto::Action {
                step_index: s.step_index,
                actor_position: s.actor_position.clone(),
                actor_name: s.actor_name.clone(),
                is_target,
                action: s.action,
                action_label,
                action_color_kind: s.action_color_kind,
                amount: disp_amount,
                amount_bb: disp_amount_bb,
                pot_pct: s.pot_pct,
                is_allin: s.is_allin,
            });
        }
        flush_folds(&mut fold_run, &mut items);

        plain_streets.push(PlainStreetDto {
            street: st_slug,
            title,
            players_count,
            initial_pot: init_pot,
            initial_pot_bb: init_pot_bb,
            board_cards,
            items,
        });
    }

    let showdown: Vec<PlainShowdownDto> = seats
        .iter()
        .filter(|s| s.went_to_sd && !s.hole_cards.is_empty())
        .map(|s| PlainShowdownDto {
            seat_no: s.seat_no,
            position: s.position.clone(),
            player_name: s.player_name.clone(),
            hole_cards: s.hole_cards.clone(),
            won_at_sd: s.won_at_sd,
            net: s.net,
            net_bb: s.net_bb,
        })
        .collect();

    let has_allin_ev = (h.flags & hand_flags::HAS_ALLIN_EQUITY) != 0;
    let allin_ev: Vec<PlainAllinEvDto> = if has_allin_ev {
        seats
            .iter()
            .filter(|s| (s.ev_diff_bb).abs() > 1e-4 || s.went_to_sd)
            .map(|s| PlainAllinEvDto {
                seat_no: s.seat_no,
                position: s.position.clone(),
                player_name: s.player_name.clone(),
                net_bb: s.net_bb,
                ev_net_bb: s.ev_net_bb,
                ev_diff_bb: s.ev_diff_bb,
            })
            .collect()
    } else {
        vec![]
    };

    // Compose clean copyable plain_text
    let mut plain_lines: Vec<String> = Vec::new();
    plain_lines.push(header_line.clone());
    for s in &seats {
        let vpip_s = s
            .live_stats
            .vpip_pct
            .map(|v| format!("{v:.0}"))
            .unwrap_or_else(|| "--".into());
        let pfr_s = s
            .live_stats
            .pfr_pct
            .map(|v| format!("{v:.0}"))
            .unwrap_or_else(|| "--".into());
        let cards_s = if s.hole_cards.is_empty() {
            String::new()
        } else {
            format!(" [{}]", s.hole_cards.join(" "))
        };
        plain_lines.push(format!(
            "{:<5} {:<16} {} ({:.1}bb) · {}/{}{}",
            s.position,
            s.player_name,
            fmt_money(sym, s.starting_stack, is_chips),
            s.starting_stack_bb,
            vpip_s,
            pfr_s,
            cards_s
        ));
    }
    for st in &plain_streets {
        let b_str = if st.board_cards.is_empty() {
            String::new()
        } else {
            format!(" [{}]", st.board_cards.join(" "))
        };
        plain_lines.push(format!(
            "\n--- {} ({}p, pot {} / {:.1}bb){} ---",
            st.title,
            st.players_count,
            fmt_money(sym, st.initial_pot, is_chips),
            st.initial_pot_bb,
            b_str
        ));
        for item in &st.items {
            match item {
                PlainStreetItemDto::CollapsedFolds { count, .. } => {
                    plain_lines.push(format!("  {count} folds"));
                }
                PlainStreetItemDto::Action {
                    actor_position,
                    actor_name,
                    action_label,
                    ..
                } => {
                    plain_lines.push(format!("  {actor_position} ({actor_name}): {action_label}"));
                }
            }
        }
    }
    plain_lines.push(format!(
        "\nRESULT: Pot {} ({:.1}bb) | Rake {}",
        fmt_money(sym, total_pot, is_chips),
        total_pot_bb,
        fmt_money(sym, rake, is_chips)
    ));
    for w in &winners {
        let seat_net = if boards.len() <= 1 {
            seats.iter().find(|s| s.seat_no == w.seat_no)
        } else {
            None
        };
        let (amt_str, bb_str) = if let Some(s) = seat_net {
            let sign = if s.net > 0.0 {
                "+"
            } else if s.net < 0.0 {
                "-"
            } else {
                ""
            };
            (
                format!("{sign}{}", fmt_money(sym, s.net.abs(), is_chips)),
                format!("{:+.2}bb", s.net_bb),
            )
        } else {
            (
                fmt_money(sym, w.collected, is_chips),
                format!("{:.2}bb", w.collected_bb),
            )
        };
        plain_lines.push(format!(
            "  {} ({}) won {} ({}){}",
            w.position,
            w.player_name,
            amt_str,
            bb_str,
            if w.hole_cards.is_empty() {
                String::new()
            } else {
                format!(" [{}]", w.hole_cards.join(" "))
            }
        ));
    }

    let plain_text = plain_lines.join("\n");
    let room_hand_id = crate::handlers_bulochka::extract_room_hand_id_from_raw(&raw_text);
    let (tournament_id, tournament_title, tournament_buyin_raw, tournament_level) =
        if format.is_tournament() {
            let tid = pd_parsers::tournament_meta::extract_tournament_id_from_raw(room, &raw_text);
            let bi_raw =
                pd_parsers::tournament_meta::extract_tournament_buyin_raw_from_raw(room, &raw_text);
            let raw_title =
                pd_parsers::tournament_meta::extract_tournament_title_from_raw(room, &raw_text);
            let clean_title = pd_parsers::tournament_meta::clean_tournament_display_title(
                raw_title.as_deref(),
                tid.as_deref(),
                bi_raw.as_deref(),
            );
            (tid, clean_title, bi_raw, h.tournament_level.max(0))
        } else {
            (None, None, None, 0)
        };
    let has_raw_text = !raw_text.is_empty();
    let raw_text_opt = if has_raw_text { Some(raw_text) } else { None };
    let bi_cur = Currency::from_u8(h.buyin_currency);
    let bi_known = format.is_tournament() && h.buyin_is_known();

    Ok(HandDetailResponse {
        hand_uid: h.hand_uid,
        room_hand_id,
        room: room.as_str().to_string(),
        game_type: game_type_str(game_type),
        format: game_format_str(format),
        currency: currency_str(currency),
        currency_symbol: sym,
        timestamp_utc: h.timestamp_utc,
        table_max: h.table_max,
        n_players: h.n_players,
        button_seat: h.button_seat,
        sb,
        bb,
        ante,
        straddle,
        buyin_cents: if bi_known { h.buyin_cents } else { 0 },
        bounty_pool_cents: h.bounty_pool_cents,
        buyin_currency: if bi_known {
            currency_str(bi_cur)
        } else {
            "chips"
        },
        buyin_currency_symbol: if bi_known {
            currency_symbol(bi_cur)
        } else {
            ""
        },
        buyin_usd_cents: if bi_known { h.buyin_usd_cents() } else { 0 },
        buyin_known: bi_known,
        tournament_id,
        tournament_title,
        tournament_buyin_raw,
        tournament_level,
        rake,
        splash,
        total_pot,
        total_pot_bb,
        flags: HandFlagsDto {
            is_rit: (h.flags & hand_flags::HAS_RIT) != 0,
            is_two_boards: (h.flags & hand_flags::HAS_TWO_BOARDS) != 0,
            is_straddle: (h.flags & hand_flags::HAS_STRADDLE) != 0,
            is_bomb_pot: (h.flags & hand_flags::HAS_BOMB_POT) != 0,
            is_pko: (h.flags & hand_flags::HAS_PKO) != 0,
            has_allin_equity: has_allin_ev,
            has_timings: (h.flags & hand_flags::HAS_TIMINGS) != 0,
        },
        boards,
        board_texture_labels: board_texture_labels(h.board_texture_bits),
        seats,
        steps,
        plain_view: PlainViewDto {
            header_line,
            streets: plain_streets,
            result: PlainResultDto {
                total_pot,
                total_pot_bb,
                rake,
                splash,
                winners,
                showdown,
                allin_ev,
            },
            plain_text,
        },
        has_raw_text,
        raw_text: raw_text_opt,
        export_hh,
    })
}

// ============================================================================
// Batch Hand Previews (`POST /api/hands/summaries`) for Hand Viewer Rail
// ============================================================================

#[derive(Deserialize)]
pub struct HandSummariesRequest {
    pub hand_uids: Vec<u64>,
    #[serde(default)]
    pub target_player_id: Option<u64>,
    #[serde(default)]
    pub alias_id: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HandPreviewItemDto {
    pub hand_uid: u64,
    pub room: String,
    pub game_type: &'static str,
    pub position: String,
    pub player_name: String,
    pub hole_cards: Vec<String>,
    pub board_cards: Vec<String>,
    pub pot_bb: f64,
    pub net_bb: f64,
    pub timestamp_utc: i64,
}

#[derive(Serialize)]
pub struct HandSummariesResponse {
    pub items: Vec<HandPreviewItemDto>,
}

fn compute_hand_preview_final_pot(h: &HandRec, events: &[EventV2Rec]) -> i64 {
    let mut running_pot: i64 = h.splash_units.max(0);
    let mut first_collect_pot: i64 = 0;
    for ev in events {
        let act = ActionKind::from_u8(ev.action);
        if act.is_post()
            || matches!(
                act,
                ActionKind::Call | ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn
            )
        {
            running_pot += ev.amount;
        } else if act == ActionKind::UncalledReturn {
            running_pot = (running_pot - ev.amount).max(0);
        } else if matches!(act, ActionKind::Collect | ActionKind::CashOut)
            && first_collect_pot == 0
            && ev.pot_before > 0
        {
            first_collect_pot = ev.pot_before;
        }
    }
    running_pot.max(first_collect_pot).max(0)
}

fn resolve_target_player_for_players(
    players: &[PlayerHandRec],
    target_player_id: Option<u64>,
    alias_pids: Option<&HashSet<u64>>,
) -> Option<u64> {
    if let Some(pid) = target_player_id.filter(|&p| p > 0) {
        if players.iter().any(|p| p.player_id == pid) {
            return Some(pid);
        }
    }
    if let Some(pids) = alias_pids.filter(|s| !s.is_empty()) {
        // Prefer IS_HERO alias member with hole cards, then hole cards, then IS_HERO, then any seated member.
        if let Some(p) = players
            .iter()
            .find(|p| {
                pids.contains(&p.player_id)
                    && (p.preflop_flags & pf_flags::IS_HERO) != 0
                    && p.hole_len >= 2
            })
            .or_else(|| {
                players
                    .iter()
                    .find(|p| pids.contains(&p.player_id) && p.hole_len >= 2)
            })
            .or_else(|| {
                players.iter().find(|p| {
                    pids.contains(&p.player_id) && (p.preflop_flags & pf_flags::IS_HERO) != 0
                })
            })
            .or_else(|| players.iter().find(|p| pids.contains(&p.player_id)))
        {
            return Some(p.player_id);
        }
    }
    None
}

fn select_focus_player<'a>(
    players: &'a [PlayerHandRec],
    target_pid: Option<u64>,
) -> Option<&'a PlayerHandRec> {
    target_pid
        .and_then(|pid| players.iter().find(|p| p.player_id == pid))
        .or_else(|| {
            players
                .iter()
                .find(|p| (p.preflop_flags & pf_flags::IS_HERO) != 0)
        })
        .or_else(|| players.iter().find(|p| p.hole_len >= 2))
        .or_else(|| players.first())
}

fn build_hand_preview_item_from_parts(
    h: HandRec,
    focus: Option<&PlayerHandRec>,
    player_name_opt: Option<&str>,
    final_pot: i64,
) -> HandPreviewItemDto {
    let uid = h.hand_uid;
    let bb_f = h.bb_units.max(1) as f64;
    let room = Room::from_u8(h.room_id).as_str().to_string();
    let game_type = game_type_str(GameType::from_u8(h.game_type));

    let mut board_cards = Vec::new();
    let blen = (h.board_lens[0] as usize).min(5);
    for i in 0..blen {
        let c = Card(h.boards[i]);
        if c.is_valid() {
            board_cards.push(c.to_string());
        }
    }

    let (position, player_name, hole_cards, net_bb) = if let Some(p) = focus {
        let name = player_name_opt
            .map(str::to_string)
            .unwrap_or_else(|| format!("Seat {}", p.seat_no));
        let mut hc = Vec::with_capacity(p.hole_len as usize);
        for i in 0..(p.hole_len as usize).min(6) {
            let c = Card(p.hole_cards[i]);
            if c.is_valid() {
                hc.push(c.to_string());
            }
        }
        (
            Position::from_u8(canonical_table_position(&h, p))
                .as_str()
                .to_string(),
            name,
            hc,
            (p.net_units as f64) / bb_f,
        )
    } else {
        ("UNK".to_string(), String::new(), Vec::new(), 0.0)
    };

    HandPreviewItemDto {
        hand_uid: uid,
        room,
        game_type,
        position,
        player_name,
        hole_cards,
        board_cards,
        pot_bb: (final_pot as f64) / bb_f,
        net_bb,
        timestamp_utc: h.timestamp_utc,
    }
}

fn build_hand_preview_item(
    db: &Database,
    stored: &StoredHand,
    target_pid: Option<u64>,
) -> HandPreviewItemDto {
    let focus = select_focus_player(&stored.players, target_pid);
    let owned_name = focus.and_then(|p| db.player_name_owned(p.player_id).map(|(_, n)| n));
    let final_pot = compute_hand_preview_final_pot(&stored.hand, &stored.events);
    build_hand_preview_item_from_parts(stored.hand, focus, owned_name.as_deref(), final_pot)
}

fn select_deal_seat_for_export<'a>(
    players_sorted: &'a [PlayerHandRec],
    hero_seat_no: Option<u8>,
) -> Option<&'a PlayerHandRec> {
    if let Some(hs) = hero_seat_no {
        return players_sorted.iter().find(|p| p.seat_no == hs && p.hole_len > 0);
    }
    if let Some(hero_rec) = players_sorted
        .iter()
        .find(|p| (p.preflop_flags & pd_model::pf_flags::IS_HERO) != 0)
    {
        return (hero_rec.hole_len > 0).then_some(hero_rec);
    }
    players_sorted.iter().find(|p| p.hole_len > 0)
}

/// Block-grouped batch loader for `POST /api/hands/summaries`.
///
/// Groups requested UIDs by `(segment_id, event_block_idx)` and `(segment_id, player_block_idx)`
/// so each Zstd event/player block is decompressed AT MOST ONCE, skips unused `raw_*.zst` text
/// decompression completely, batches player-name lookups, and preserves exact output ordering
/// (including duplicate UIDs, missing/tombstoned filtering, and live card overlays).
pub(crate) fn load_batch_hand_summaries(
    db: &Database,
    uids: &[u64],
    target_pid: Option<u64>,
    alias_pids: Option<&HashSet<u64>>,
) -> ApiResult<Vec<HandPreviewItemDto>> {
    use rayon::prelude::*;
    use std::collections::BTreeMap;

    if uids.is_empty() {
        return Ok(Vec::new());
    }

    let segments = db.segments();
    if segments.is_empty() {
        return Ok(Vec::new());
    }

    // Build fast UID -> (seg_idx, local_idx) lookup matching `Database::find_hand_location_by_uid`
    // (reverse manifest priority + dense O(1) probe + binary search fallback + tombstone check).
    let seg_ranges: Vec<Option<(u64, u64)>> =
        segments.iter().map(|s| s.hand_uid_range()).collect();
    let mut ordered_ends: Option<Vec<u64>> = Some(Vec::with_capacity(segments.len()));
    let mut prev_end: Option<u64> = None;
    for r in &seg_ranges {
        let Some((first_uid, last_uid)) = *r else {
            ordered_ends = None;
            break;
        };
        if prev_end.is_some_and(|pe| first_uid <= pe) {
            ordered_ends = None;
            break;
        }
        if let Some(ref mut ends) = ordered_ends {
            ends.push(last_uid);
        }
        prev_end = Some(last_uid);
    }

    let tombstoned = db.tombstoned_uploads();
    let has_tombstones = !tombstoned.is_empty();

    const POT_META_FILENAME: &str = "pot_meta.bin";
    const POT_META_MAGIC: [u8; 8] = *b"PDPOTM01";
    const POT_META_VERSION: u32 = 1;
    const POT_META_HEADER_BYTES: usize = 48;
    const POT_META_HAND_BYTES: usize = 64;
    const POT_META_FLAGS_OFFSET: usize = 53;
    const POT_META_FLAG_FALLBACK: u8 = 1 << 1;

    /// Zero-copy reader for `pot_meta.bin::final_pot_units` (bytes `0..8` of each 64B
    /// `PotHandMeta` record). Mathematically bit-exact with `compute_hand_preview_final_pot`:
    /// both initialize `pot = hand.splash_units.max(0)`, add `ev.amount` on every `is_post()`
    /// and `Call|Bet|Raise|AllIn`, clamp `(pot - ev.amount).max(0)` on `UncalledReturn`,
    /// capture the first positive `ev.pot_before` on `Collect|CashOut`, and return
    /// `pot.max(first_collect_pot).max(0)`. Hands flagged `META_FLAG_FALLBACK` fall back to
    /// `events.zst`.
    struct PotMetaFinalPotReader {
        mmap: pd_storage::Mmap,
        n_hands: usize,
    }

    impl PotMetaFinalPotReader {
        fn open(seg: &pd_storage::SegmentReader) -> Option<Self> {
            let mmap =
                seg.open_sidecar_mmap(POT_META_FILENAME, POT_META_MAGIC, POT_META_VERSION)?;
            let hdr = pd_storage::read_sidecar_header(&mmap)?;
            let n_hands = usize::try_from(hdr.n_hands).ok()?;
            if n_hands != seg.hands().len() {
                return None;
            }
            let n_vals = hdr.flags as usize;
            let hands_bytes = n_hands.checked_mul(POT_META_HAND_BYTES)?;
            let vals_bytes = n_vals.checked_mul(8)?;
            let expected_len = POT_META_HEADER_BYTES
                .checked_add(hands_bytes)?
                .checked_add(vals_bytes)?;
            if mmap.len() != expected_len {
                return None;
            }
            Some(Self { mmap, n_hands })
        }

        #[inline]
        fn final_pot(&self, local_idx: usize) -> Option<i64> {
            if local_idx >= self.n_hands {
                return None;
            }
            let off = POT_META_HEADER_BYTES + local_idx * POT_META_HAND_BYTES;
            if (self.mmap[off + POT_META_FLAGS_OFFSET] & POT_META_FLAG_FALLBACK) != 0 {
                return None;
            }
            let raw = i64::from_le_bytes(self.mmap[off..off + 8].try_into().ok()?);
            Some(raw.max(0))
        }
    }

    enum SegUidLookup {
        Absent,
        Tombstoned,
        Found(usize, u32),
    }

    let locate_uid = |hand_uid: u64| -> Option<(usize, u32)> {
        let check_seg = |si: usize| -> SegUidLookup {
            let Some((first_uid, last_uid)) = seg_ranges[si] else {
                return SegUidLookup::Absent;
            };
            if hand_uid < first_uid || hand_uid > last_uid {
                return SegUidLookup::Absent;
            }
            let hands = segments[si].hands();
            let dense_idx = (hand_uid - first_uid) as usize;
            let local_idx = if last_uid - first_uid == (hands.len().saturating_sub(1)) as u64
                && hands.get(dense_idx).is_some_and(|h| h.hand_uid == hand_uid)
            {
                dense_idx
            } else if let Ok(idx) = hands.binary_search_by_key(&hand_uid, |h| h.hand_uid) {
                idx
            } else {
                return SegUidLookup::Absent;
            };
            let hand = &hands[local_idx];
            if has_tombstones && tombstoned.contains(&hand.upload_id) {
                return SegUidLookup::Tombstoned;
            }
            SegUidLookup::Found(si, local_idx as u32)
        };

        if let Some(ref ends) = ordered_ends {
            let si = ends.partition_point(|&end| end < hand_uid);
            if si < segments.len() {
                return match check_seg(si) {
                    SegUidLookup::Found(seg_i, idx) => Some((seg_i, idx)),
                    SegUidLookup::Absent | SegUidLookup::Tombstoned => None,
                };
            }
            return None;
        }
        for si in (0..segments.len()).rev() {
            match check_seg(si) {
                SegUidLookup::Found(seg_i, idx) => return Some((seg_i, idx)),
                // Match `Database::find_hand_location_by_uid` + `get_hand_by_uid`:
                // the newest segment containing `hand_uid` wins even when tombstoned;
                // never fall through to an older overlapping segment.
                SegUidLookup::Tombstoned => return None,
                SegUidLookup::Absent => {}
            }
        }
        None
    };

    let mut uid_to_slot: Vec<Option<usize>> = Vec::with_capacity(uids.len());
    let mut loc_to_slot: HashMap<(usize, u32), usize> = HashMap::with_capacity(uids.len());
    let mut by_seg: BTreeMap<usize, Vec<(usize, u32)>> = BTreeMap::new();
    let mut n_unique = 0usize;

    for &uid in uids {
        if let Some((si, local_idx)) = locate_uid(uid) {
            let slot = *loc_to_slot.entry((si, local_idx)).or_insert_with(|| {
                let id = n_unique;
                n_unique += 1;
                by_seg.entry(si).or_default().push((id, local_idx));
                id
            });
            uid_to_slot.push(Some(slot));
        } else {
            uid_to_slot.push(None);
        }
    }

    if n_unique == 0 {
        return Ok(Vec::new());
    }

    let apply_overlays = db.has_overlays();
    let overlays = db.card_overlay_view();

    struct DecodedPreviewHand {
        slot: usize,
        hand: HandRec,
        focus: Option<PlayerHandRec>,
        final_pot: i64,
    }

    let decode_segment = |(si, seg_reqs): (usize, Vec<(usize, u32)>)| -> ApiResult<Vec<DecodedPreviewHand>> {
        let seg = &segments[si];
        let hands = seg.hands();
        let n_req = seg_reqs.len();

        // 1. Final pot pass: zero-Zstd `pot_meta.bin` mmap lookup when present (proven
        // bit-exact with `compute_hand_preview_final_pot`), falling back to grouped
        // `events.zst` decompression (each Zstd event block decompressed AT MOST ONCE)
        // only when `pot_meta.bin` is absent or a hand carries `META_FLAG_FALLBACK`.
        let mut final_pots = vec![0i64; n_req];
        let pot_meta = PotMetaFinalPotReader::open(seg);
        let mut need_event_reqs: Vec<(usize, u32)> = Vec::new();
        if let Some(ref pm) = pot_meta {
            for (req_i, &(_, local_idx)) in seg_reqs.iter().enumerate() {
                if let Some(pot) = pm.final_pot(local_idx as usize) {
                    final_pots[req_i] = pot;
                } else {
                    need_event_reqs.push((req_i, local_idx));
                }
            }
        } else {
            need_event_reqs.extend(
                seg_reqs
                    .iter()
                    .enumerate()
                    .map(|(req_i, &(_, local_idx))| (req_i, local_idx)),
            );
        }

        if !need_event_reqs.is_empty() {
            if !seg.is_v2() {
                for (req_i, local_idx) in need_event_reqs {
                    let hand = &hands[local_idx as usize];
                    final_pots[req_i] =
                        compute_hand_preview_final_pot(hand, seg.hand_events(hand));
                }
            } else {
                let mut ev_order: Vec<(usize, usize, u32)> = need_event_reqs
                    .into_iter()
                    .map(|(req_i, local_idx)| {
                        (seg.event_block_for_hand_idx(local_idx), req_i, local_idx)
                    })
                    .collect();
                ev_order.sort_unstable_by_key(|&(blk, _, local_idx)| (blk, local_idx));

                let last_ev_blk = ev_order.last().map(|&(b, _, _)| b).unwrap_or(0);
                let mut ev_cursor = pd_storage::EventSuperchunkCursor::new(seg);
                for (_, req_i, local_idx) in ev_order {
                    let hand = &hands[local_idx as usize];
                    if hand.event_count == 0 {
                        final_pots[req_i] = compute_hand_preview_final_pot(hand, &[]);
                        continue;
                    }
                    match ev_cursor.hand_events_bounded(local_idx, last_ev_blk, None) {
                        Ok(evs) => {
                            final_pots[req_i] = compute_hand_preview_final_pot(hand, evs);
                        }
                        Err(_) => {
                            let evs = seg.read_hand_events(hand)?;
                            final_pots[req_i] = compute_hand_preview_final_pot(hand, &evs);
                        }
                    }
                }
            }
        }

        // 2. Grouped player-block pass: decompress each Zstd player block AT MOST ONCE using
        // WS1's zero-LRU-thrashing `read_player_positions_ephemeral` for sparse batches, falling
        // back to sequential super-chunk bulk scan only when touching >= 50% of the segment's blocks.
        let mut hand_players: Vec<Vec<PlayerHandRec>> = Vec::with_capacity(n_req);
        if !seg.is_v2() {
            for &(_, local_idx) in &seg_reqs {
                hand_players.push(seg.hand_players(local_idx));
            }
        } else if let Some((offsets, positions)) = seg.hand_players_index() {
            let n_hands = seg.header().n_hands as usize;
            let mut needed_blocks: HashSet<usize> = HashSet::new();
            let mut all_positions: Vec<u32> = Vec::with_capacity(n_req * 6);
            let mut valid_spans = true;
            for &(_, local_idx) in &seg_reqs {
                let idx = local_idx as usize;
                if idx >= n_hands {
                    valid_spans = false;
                    break;
                }
                let start = offsets[idx] as usize;
                let end = offsets[idx + 1] as usize;
                if start > end || end > positions.len() {
                    valid_spans = false;
                    break;
                }
                for &pos in &positions[start..end] {
                    needed_blocks.insert((pos as usize) / pd_storage::segment::PLAYER_BLOCK_RECS);
                    all_positions.push(pos);
                }
            }

            let dense_bulk_wins =
                needed_blocks.len() >= 64 && needed_blocks.len() * 2 >= seg.player_block_count();
            if valid_spans && !dense_bulk_wins {
                let recs = seg.read_player_positions_ephemeral(&all_positions)?;
                let mut by_hand: HashMap<u32, Vec<PlayerHandRec>> =
                    HashMap::with_capacity(n_req);
                for rec in recs {
                    by_hand.entry(rec.hand_local_idx).or_default().push(rec);
                }
                for seats in by_hand.values_mut() {
                    if seats.len() > 1 {
                        seats.sort_unstable_by_key(|r| r.seat_idx);
                    }
                }
                for &(_, local_idx) in &seg_reqs {
                    hand_players.push(by_hand.get(&local_idx).cloned().unwrap_or_default());
                }
            } else if valid_spans {
                // Touching >= 50% of a large segment's player blocks: single sequential 64-block
                // bulk pass with early stop once all needed blocks are collected.
                let mut block_slots: HashMap<usize, Vec<(usize, usize, usize)>> =
                    HashMap::with_capacity(needed_blocks.len());
                let mut slots_opt: Vec<Vec<Option<PlayerHandRec>>> = Vec::with_capacity(n_req);
                for (req_i, &(_, local_idx)) in seg_reqs.iter().enumerate() {
                    let idx = local_idx as usize;
                    let start = offsets[idx] as usize;
                    let end = offsets[idx + 1] as usize;
                    let span = &positions[start..end];
                    slots_opt.push(vec![None; span.len()]);
                    for (seat_i, &pos) in span.iter().enumerate() {
                        let p = pos as usize;
                        let blk = p / pd_storage::segment::PLAYER_BLOCK_RECS;
                        let rel = p % pd_storage::segment::PLAYER_BLOCK_RECS;
                        block_slots.entry(blk).or_default().push((req_i, seat_i, rel));
                    }
                }

                let mut remaining = block_slots.len();
                let done_flag = AtomicBool::new(remaining == 0);
                let mut blk_idx = 0usize;
                let mut blk_buf = Vec::new();
                let mut comp_buf = Vec::new();
                let scan_res = seg.for_each_player_block_bulk_cancellable(
                    Some(&done_flag),
                    &mut blk_buf,
                    &mut comp_buf,
                    |blk| {
                        if let Some(entries) = block_slots.get(&blk_idx) {
                            for &(req_i, seat_i, rel) in entries {
                                if let Some(&rec) = blk.get(rel) {
                                    slots_opt[req_i][seat_i] = Some(rec);
                                }
                            }
                            remaining = remaining.saturating_sub(1);
                            if remaining == 0 {
                                done_flag.store(true, Ordering::Relaxed);
                            }
                        }
                        blk_idx += 1;
                    },
                );
                match scan_res {
                    Ok(()) => {}
                    Err(pd_storage::StorageError::Cancelled) if remaining == 0 => {}
                    Err(e) => return Err(e.into()),
                }
                for seats in slots_opt {
                    hand_players.push(seats.into_iter().flatten().collect());
                }
            } else {
                for &(_, local_idx) in &seg_reqs {
                    hand_players.push(seg.hand_players(local_idx));
                }
            }
        } else {
            for &(_, local_idx) in &seg_reqs {
                hand_players.push(seg.hand_players(local_idx));
            }
        }

        // 3. Apply live card overlays and select focus seat for each hand.
        let mut out = Vec::with_capacity(n_req);
        for (req_i, ((slot, local_idx), mut players)) in
            seg_reqs.into_iter().zip(hand_players.into_iter()).enumerate()
        {
            let mut hand = hands[local_idx as usize];
            let mut exposed_cnt = 0usize;
            for p in &mut players {
                if apply_overlays {
                    overlays.apply(p);
                }
                if p.hole_len > 0 {
                    exposed_cnt += 1;
                }
            }
            if exposed_cnt >= 2 {
                hand.flags |= hand_flags::HAS_EXPOSED_CARDS;
            }
            let resolved_pid =
                resolve_target_player_for_players(&players, target_pid, alias_pids);
            let focus = select_focus_player(&players, resolved_pid).copied();
            out.push(DecodedPreviewHand {
                slot,
                hand,
                focus,
                final_pot: final_pots[req_i],
            });
        }
        Ok(out)
    };

    let seg_batches: Vec<(usize, Vec<(usize, u32)>)> = by_seg.into_iter().collect();
    let decoded_groups: Vec<Vec<DecodedPreviewHand>> = if seg_batches.len() > 1 {
        seg_batches
            .into_par_iter()
            .map(decode_segment)
            .collect::<ApiResult<Vec<_>>>()?
    } else {
        seg_batches
            .into_iter()
            .map(decode_segment)
            .collect::<ApiResult<Vec<_>>>()?
    };

    // 4. Batch-resolve all focus player names once.
    let mut focus_pids: Vec<u64> = Vec::with_capacity(n_unique);
    for grp in &decoded_groups {
        for item in grp {
            if let Some(p) = &item.focus {
                focus_pids.push(p.player_id);
            }
        }
    }
    focus_pids.sort_unstable();
    focus_pids.dedup();
    let player_names = db.player_names_batch(&focus_pids);

    let mut slot_items: Vec<Option<HandPreviewItemDto>> = vec![None; n_unique];
    for grp in decoded_groups {
        for item in grp {
            let name_opt = item
                .focus
                .as_ref()
                .and_then(|p| player_names.get(&p.player_id).map(|(_, n)| n.as_str()));
            slot_items[item.slot] = Some(build_hand_preview_item_from_parts(
                item.hand,
                item.focus.as_ref(),
                name_opt,
                item.final_pot,
            ));
        }
    }

    // 5. Reassemble response in exact requested UID order (preserving duplicates & skipping missing).
    let mut out = Vec::with_capacity(uids.len());
    for slot_opt in uid_to_slot {
        if let Some(slot) = slot_opt {
            if let Some(dto) = &slot_items[slot] {
                out.push(dto.clone());
            }
        }
    }
    Ok(out)
}

pub async fn batch_hand_summaries(
    State(state): State<Arc<AppState>>,
    Json(req): Json<HandSummariesRequest>,
) -> ApiResult<Json<HandSummariesResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let uids: Vec<u64> = req.hand_uids.into_iter().take(500).collect();
    let target_pid = req.target_player_id;
    let alias_id = req.alias_id;
    let state_cl = state.clone();

    let items = tokio::task::spawn_blocking(move || -> ApiResult<Vec<HandPreviewItemDto>> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let alias_pids: Option<HashSet<u64>> = alias_id
            .filter(|&a| a > 0)
            .and_then(|aid| {
                crate::dto::resolve_subject_global(
                    &state_cl,
                    &db,
                    &crate::dto::SubjectSpec::Alias { alias_id: aid },
                )
                .ok()
                .and_then(|(s, _)| s.explicit_members())
                .map(|ms| ms.into_iter().map(|m| m.player_id).collect())
            });
        load_batch_hand_summaries(&db, &uids, target_pid, alias_pids.as_ref())
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(HandSummariesResponse { items }))
}

// ============================================================================
// Persistent Starred Hands (`hand_bookmarks` in active `.pddb/meta.sqlite`)
// ============================================================================

const MAX_STAR_NOTE_CHARS: usize = 500;
const MAX_STAR_FETCH_LIMIT: usize = 2000;

fn normalize_star_note(raw: &str) -> String {
    raw.trim().chars().take(MAX_STAR_NOTE_CHARS).collect()
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

fn map_folder_storage_err(err: pd_storage::StorageError) -> ApiError {
    match &err {
        pd_storage::StorageError::InvalidIndex(msg) => {
            if msg.contains("already exists") {
                ApiError::conflict("Папка с таким именем уже существует")
            } else {
                ApiError::bad_request(msg.clone())
            }
        }
        pd_storage::StorageError::Sqlite(sql_err) => {
            let msg = sql_err.to_string();
            if msg.contains("UNIQUE constraint") {
                ApiError::conflict("Папка с таким именем уже существует")
            } else {
                ApiError::from(err)
            }
        }
        _ => ApiError::from(err),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct HandBookmarkFolderDto {
    pub folder_id: i64,
    pub name: String,
    pub color: String,
    pub count: usize,
    pub created_at: i64,
    pub updated_at: i64,
}

impl HandBookmarkFolderDto {
    fn from_record(r: HandBookmarkFolderRecord, count: usize) -> Self {
        Self {
            folder_id: r.folder_id,
            name: r.name,
            color: r.color,
            count,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

fn build_folders_snapshot(
    db: &Database,
    all_bookmarks: &[HandBookmarkRecord],
) -> ApiResult<(Vec<HandBookmarkFolderDto>, HashMap<i64, String>, usize, usize)> {
    let raw_folders = db.list_hand_bookmark_folders()?;
    let mut names = HashMap::with_capacity(raw_folders.len());
    for (rec, _) in &raw_folders {
        names.insert(rec.folder_id, rec.name.clone());
    }
    let mut live_counts: HashMap<i64, usize> = HashMap::with_capacity(raw_folders.len());
    let mut total_all = 0usize;
    let mut unfiled_count = 0usize;
    for b in all_bookmarks {
        if !db.hand_uid_is_live(b.hand_uid) {
            continue;
        }
        total_all += 1;
        match b.folder_id.filter(|fid| names.contains_key(fid)) {
            Some(fid) => *live_counts.entry(fid).or_insert(0) += 1,
            None => unfiled_count += 1,
        }
    }
    let folders = raw_folders
        .into_iter()
        .map(|(rec, _)| {
            let cnt = live_counts.get(&rec.folder_id).copied().unwrap_or(0);
            HandBookmarkFolderDto::from_record(rec, cnt)
        })
        .collect();
    Ok((folders, names, unfiled_count, total_all))
}

#[derive(Clone, Debug, Serialize)]
pub struct HandBookmarkDto {
    pub hand_uid: u64,
    pub target_player_id: Option<u64>,
    pub note: String,
    pub folder_id: Option<i64>,
    pub folder_name: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl HandBookmarkDto {
    fn from_record(r: HandBookmarkRecord, folder_names: &HashMap<i64, String>) -> Self {
        let folder_name = r.folder_id.and_then(|fid| folder_names.get(&fid).cloned());
        Self {
            hand_uid: r.hand_uid,
            target_player_id: r.target_player_id,
            note: r.note,
            folder_id: r.folder_id,
            folder_name,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

impl From<HandBookmarkRecord> for HandBookmarkDto {
    fn from(r: HandBookmarkRecord) -> Self {
        Self {
            hand_uid: r.hand_uid,
            target_player_id: r.target_player_id,
            note: r.note,
            folder_id: r.folder_id,
            folder_name: None,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

#[derive(Serialize)]
pub struct StarredHandIdsResponse {
    pub count: usize,
    pub total_all: usize,
    pub unfiled_count: usize,
    pub folders: Vec<HandBookmarkFolderDto>,
    pub items: Vec<HandBookmarkDto>,
}

#[derive(Deserialize)]
pub struct StarredHandsQuery {
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub folder_id: Option<i64>,
    #[serde(default)]
    pub unfiled: Option<bool>,
}

#[derive(Serialize)]
pub struct StarredHandItemDto {
    pub hand_uid: u64,
    pub target_player_id: Option<u64>,
    pub note: String,
    pub folder_id: Option<i64>,
    pub folder_name: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub room: String,
    pub game_type: &'static str,
    pub format: &'static str,
    pub buyin_cents: i32,
    pub buyin_currency: &'static str,
    pub buyin_known: bool,
    pub buyin_usd_cents: Option<i32>,
    pub position: String,
    pub player_name: String,
    pub hole_cards: Vec<String>,
    pub board_cards: Vec<String>,
    pub pot_bb: f64,
    pub net_bb: f64,
    pub timestamp_utc: i64,
}

#[derive(Serialize)]
pub struct StarredHandsListResponse {
    pub total: usize,
    pub total_all: usize,
    pub unfiled_count: usize,
    pub folders: Vec<HandBookmarkFolderDto>,
    pub stale_count: usize,
    pub items: Vec<StarredHandItemDto>,
}

#[derive(Deserialize)]
pub struct UpsertStarredHandRequest {
    #[serde(default)]
    pub target_player_id: Option<u64>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub folder_id: Option<Option<i64>>,
}

#[derive(Serialize)]
pub struct StarredHandUpsertResponse {
    pub bookmark: HandBookmarkDto,
    pub total_starred: usize,
}

#[derive(Serialize)]
pub struct StarredFoldersListResponse {
    pub total_all: usize,
    pub unfiled_count: usize,
    pub folders: Vec<HandBookmarkFolderDto>,
}

#[derive(Deserialize)]
pub struct CreateStarredFolderRequest {
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Serialize)]
pub struct StarredFolderMutationResponse {
    pub folder: HandBookmarkFolderDto,
    pub total_all: usize,
    pub unfiled_count: usize,
    pub folders: Vec<HandBookmarkFolderDto>,
}

#[derive(Deserialize)]
pub struct RenameStarredFolderRequest {
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Serialize)]
pub struct DeleteStarredFolderResponse {
    pub deleted: bool,
    pub total_all: usize,
    pub unfiled_count: usize,
    pub folders: Vec<HandBookmarkFolderDto>,
}

#[derive(Deserialize)]
pub struct MoveStarredHandsRequest {
    pub hand_uids: Vec<u64>,
    #[serde(default)]
    pub folder_id: Option<i64>,
}

#[derive(Serialize)]
pub struct MoveStarredHandsResponse {
    pub moved: usize,
    pub total_all: usize,
    pub unfiled_count: usize,
    pub folders: Vec<HandBookmarkFolderDto>,
}

#[derive(Serialize)]
pub struct DeleteStarredHandResponse {
    pub removed: bool,
    pub total_starred: usize,
}

#[derive(Serialize)]
pub struct ClearStarredHandsResponse {
    pub removed: usize,
    pub total_starred: usize,
}

#[derive(Deserialize)]
pub struct ExportStarredHandsRawRequest {
    #[serde(default)]
    pub hand_uids: Option<Vec<u64>>,
}

#[derive(Serialize)]
pub struct StarredHandsRawResponse {
    pub count: usize,
    pub missing: usize,
    pub text: String,
}

pub async fn list_starred_hand_ids(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<StarredHandIdsResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<StarredHandIdsResponse> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let all = db.list_hand_bookmarks()?;
        let (folders, names, unfiled_count, total_all) = build_folders_snapshot(&db, &all)?;
        let items: Vec<HandBookmarkDto> = all
            .into_iter()
            .filter(|r| db.hand_uid_is_live(r.hand_uid))
            .map(|r| HandBookmarkDto::from_record(r, &names))
            .collect();
        Ok(StarredHandIdsResponse {
            count: items.len(),
            total_all,
            unfiled_count,
            folders,
            items,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn list_starred_hands(
    State(state): State<Arc<AppState>>,
    Query(q): Query<StarredHandsQuery>,
) -> ApiResult<Json<StarredHandsListResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let limit = q.limit.unwrap_or(500).clamp(1, MAX_STAR_FETCH_LIMIT);
    let offset = q.offset.unwrap_or(0);
    let filter_unfiled = q.unfiled.unwrap_or(false);
    let filter_folder_id = if filter_unfiled { None } else { q.folder_id };

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<StarredHandsListResponse> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let all = db.list_hand_bookmarks()?;
        let (folders, names, unfiled_count, total_all) = build_folders_snapshot(&db, &all)?;
        let mut stale_count = 0usize;
        let filtered: Vec<HandBookmarkRecord> = all
            .into_iter()
            .filter(|b| {
                if filter_unfiled {
                    b.folder_id.is_none_or(|fid| !names.contains_key(&fid))
                } else if let Some(fid) = filter_folder_id {
                    b.folder_id == Some(fid)
                } else {
                    true
                }
            })
            .filter(|b| {
                if db.hand_uid_is_live(b.hand_uid) {
                    true
                } else {
                    stale_count += 1;
                    false
                }
            })
            .collect();
        let total = filtered.len();
        let start = offset.min(total);
        let mut items = Vec::with_capacity(limit.min(total.saturating_sub(start)));

        for b in filtered.into_iter().skip(start).take(limit) {
            let Some(stored) = db.get_hand_by_uid(b.hand_uid)? else {
                continue;
            };
            let preview = build_hand_preview_item(&db, &stored, b.target_player_id);
            let h = &stored.hand;
            let format = GameFormat::from_u8(h.format);
            let bi_known = format.is_tournament() && h.buyin_is_known();
            let bi_cur = Currency::from_u8(h.buyin_currency);
            let folder_name = b.folder_id.and_then(|fid| names.get(&fid).cloned());

            items.push(StarredHandItemDto {
                hand_uid: b.hand_uid,
                target_player_id: b.target_player_id,
                note: b.note,
                folder_id: b.folder_id,
                folder_name,
                created_at: b.created_at,
                updated_at: b.updated_at,
                room: preview.room,
                game_type: preview.game_type,
                format: game_format_str(format),
                buyin_cents: if bi_known { h.buyin_cents } else { 0 },
                buyin_currency: if bi_known {
                    currency_str(bi_cur)
                } else {
                    "chips"
                },
                buyin_known: bi_known,
                buyin_usd_cents: bi_known.then(|| h.buyin_usd_cents()),
                position: preview.position,
                player_name: preview.player_name,
                hole_cards: preview.hole_cards,
                board_cards: preview.board_cards,
                pot_bb: preview.pot_bb,
                net_bb: preview.net_bb,
                timestamp_utc: preview.timestamp_utc,
            });
        }

        Ok(StarredHandsListResponse {
            total,
            total_all,
            unfiled_count,
            folders,
            stale_count,
            items,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn upsert_starred_hand(
    State(state): State<Arc<AppState>>,
    AxumPath(uid): AxumPath<u64>,
    Json(req): Json<UpsertStarredHandRequest>,
) -> ApiResult<Json<StarredHandUpsertResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let note_norm = req.note.as_deref().map(normalize_star_note);
    let target_pid = req.target_player_id;
    let folder_id = req.folder_id;

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<StarredHandUpsertResponse> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        if db.get_hand_by_uid(uid)?.is_none() {
            return Err(ApiError::not_found(format!("hand #{uid} not found")));
        }
        let rec = db
            .upsert_hand_bookmark(uid, target_pid, note_norm.as_deref(), folder_id)
            .map_err(map_folder_storage_err)?;
        let all = db.list_hand_bookmarks()?;
        let (_folders, names, _unfiled, total_starred) = build_folders_snapshot(&db, &all)?;
        Ok(StarredHandUpsertResponse {
            bookmark: HandBookmarkDto::from_record(rec, &names),
            total_starred,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn list_starred_folders(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<StarredFoldersListResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<StarredFoldersListResponse> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let all = db.list_hand_bookmarks()?;
        let (folders, _names, unfiled_count, total_all) = build_folders_snapshot(&db, &all)?;
        Ok(StarredFoldersListResponse {
            total_all,
            unfiled_count,
            folders,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn create_starred_folder(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateStarredFolderRequest>,
) -> ApiResult<Json<StarredFolderMutationResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let name = req.name.trim().to_string();
    let color = req.color.unwrap_or_default();
    if name.is_empty() {
        return Err(ApiError::bad_request("Имя папки не может быть пустым"));
    }
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<StarredFolderMutationResponse> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let created = db
            .create_hand_bookmark_folder(&name, &color)
            .map_err(map_folder_storage_err)?;
        let all = db.list_hand_bookmarks()?;
        let (folders, _names, unfiled_count, total_all) = build_folders_snapshot(&db, &all)?;
        Ok(StarredFolderMutationResponse {
            folder: HandBookmarkFolderDto::from_record(created, 0),
            total_all,
            unfiled_count,
            folders,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn rename_starred_folder(
    State(state): State<Arc<AppState>>,
    AxumPath(folder_id): AxumPath<i64>,
    Json(req): Json<RenameStarredFolderRequest>,
) -> ApiResult<Json<StarredFolderMutationResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let name = req.name.trim().to_string();
    let color = req.color;
    if name.is_empty() {
        return Err(ApiError::bad_request("Имя папки не может быть пустым"));
    }
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<StarredFolderMutationResponse> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let updated = db
            .rename_hand_bookmark_folder(folder_id, &name, color.as_deref())
            .map_err(map_folder_storage_err)?
            .ok_or_else(|| ApiError::not_found(format!("starred folder {folder_id} not found")))?;
        let all = db.list_hand_bookmarks()?;
        let (folders, _names, unfiled_count, total_all) = build_folders_snapshot(&db, &all)?;
        let count = folders
            .iter()
            .find(|f| f.folder_id == updated.folder_id)
            .map(|f| f.count)
            .unwrap_or(0);
        Ok(StarredFolderMutationResponse {
            folder: HandBookmarkFolderDto::from_record(updated, count),
            total_all,
            unfiled_count,
            folders,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn delete_starred_folder(
    State(state): State<Arc<AppState>>,
    AxumPath(folder_id): AxumPath<i64>,
) -> ApiResult<Json<DeleteStarredFolderResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<DeleteStarredFolderResponse> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let deleted = db.delete_hand_bookmark_folder(folder_id)?;
        let all = db.list_hand_bookmarks()?;
        let (folders, _names, unfiled_count, total_all) = build_folders_snapshot(&db, &all)?;
        Ok(DeleteStarredFolderResponse {
            deleted,
            total_all,
            unfiled_count,
            folders,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn move_starred_hands(
    State(state): State<Arc<AppState>>,
    Json(req): Json<MoveStarredHandsRequest>,
) -> ApiResult<Json<MoveStarredHandsResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let hand_uids = req.hand_uids;
    let folder_id = req.folder_id;
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<MoveStarredHandsResponse> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let moved = db
            .move_hand_bookmarks_to_folder(&hand_uids, folder_id)
            .map_err(map_folder_storage_err)?;
        let all = db.list_hand_bookmarks()?;
        let (folders, _names, unfiled_count, total_all) = build_folders_snapshot(&db, &all)?;
        Ok(MoveStarredHandsResponse {
            moved,
            total_all,
            unfiled_count,
            folders,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn delete_starred_hand(
    State(state): State<Arc<AppState>>,
    AxumPath(uid): AxumPath<u64>,
) -> ApiResult<Json<DeleteStarredHandResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<DeleteStarredHandResponse> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let removed = db.delete_hand_bookmark(uid)?;
        let total_starred = db
            .list_hand_bookmarks()?
            .into_iter()
            .filter(|b| db.hand_uid_is_live(b.hand_uid))
            .count();
        Ok(DeleteStarredHandResponse {
            removed,
            total_starred,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn clear_starred_hands(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ClearStarredHandsResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<ClearStarredHandsResponse> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let removed = db.clear_hand_bookmarks()?;
        Ok(ClearStarredHandsResponse {
            removed,
            total_starred: 0,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

pub async fn export_starred_hands_raw(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ExportStarredHandsRawRequest>,
) -> ApiResult<Json<StarredHandsRawResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<StarredHandsRawResponse> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let bookmarks = db.list_hand_bookmarks()?;
        let selected: Vec<HandBookmarkRecord> = match req.hand_uids {
            Some(req_uids) => {
                let by_uid: HashMap<u64, HandBookmarkRecord> =
                    bookmarks.into_iter().map(|b| (b.hand_uid, b)).collect();
                let mut seen = HashSet::new();
                let mut picked = Vec::new();
                for uid in req_uids {
                    if seen.insert(uid) {
                        if let Some(b) = by_uid.get(&uid) {
                            picked.push(b.clone());
                            if picked.len() >= MAX_STAR_FETCH_LIMIT {
                                break;
                            }
                        }
                    }
                }
                picked
            }
            None => bookmarks.into_iter().take(MAX_STAR_FETCH_LIMIT).collect(),
        };

        let mut blocks = Vec::with_capacity(selected.len());
        let mut missing = 0usize;
        for b in selected {
            let Some(stored) = db.get_hand_by_uid(b.hand_uid)? else {
                missing += 1;
                continue;
            };
            let hh = build_export_hh(&db, &stored, b.target_player_id);
            let trimmed = hh.trim();
            if !trimmed.is_empty() {
                blocks.push(trimmed.to_string());
            }
        }
        let count = blocks.len();
        Ok(StarredHandsRawResponse {
            count,
            missing,
            text: blocks.join("\n\n\n"),
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// Detached Floating Native Hand Windows (`POST /api/windows/hand`, pin, resize)
// ============================================================================

fn url_encode_win_param(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for b in raw.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "%{b:02X}");
            }
        }
    }
    out
}

#[derive(Deserialize)]
pub struct OpenHandWindowApiRequest {
    pub hand_uid: u64,
    #[serde(default)]
    pub target_player_id: Option<u64>,
    #[serde(default)]
    pub alias_id: Option<i64>,
    #[serde(default)]
    pub hand_list: Vec<u64>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub mask: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub db_path: Option<String>,
}

#[derive(Deserialize)]
pub struct OpenPopupWindowApiRequest {
    pub popup_id: i64,
    #[serde(default)]
    pub page_id: Option<String>,
    #[serde(default)]
    pub subject_kind: Option<String>,
    #[serde(default)]
    pub player_id: Option<u64>,
    #[serde(default)]
    pub alias_id: Option<i64>,
    #[serde(default)]
    pub cohort_id: Option<i64>,
    #[serde(default)]
    pub subject_label: Option<String>,
    #[serde(default)]
    pub filter_json: Option<String>,
    #[serde(default)]
    pub db_path: Option<String>,
    #[serde(default)]
    pub zoom: Option<f64>,
    #[serde(default)]
    pub zoom_mode: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Serialize)]
pub struct OpenHandWindowApiResponse {
    pub ok: bool,
    pub native: bool,
    pub window_id: Option<u64>,
    pub query: String,
    pub width: u32,
    pub height: u32,
}

pub async fn open_hand_window(
    State(state): State<Arc<AppState>>,
    Json(req): Json<OpenHandWindowApiRequest>,
) -> ApiResult<Json<OpenHandWindowApiResponse>> {
    let mode = match req.mode.as_deref().unwrap_or("plain") {
        "table" => "table",
        "both" => "both",
        _ => "plain",
    };
    let unit = match req.unit.as_deref().unwrap_or("bb") {
        "cash" => "cash",
        _ => "bb",
    };

    let (width, height, min_width, min_height) = match mode {
        "table" => (780u32, 620u32, 520u32, 460u32),
        "both" => (1100u32, 680u32, 760u32, 480u32),
        _ => (472u32, 780u32, 380u32, 400u32),
    };

    let mut q = format!(
        "popout=hand&hand_uid={}&view={mode}&unit={unit}&mask={}",
        req.hand_uid,
        if req.mask { "1" } else { "0" }
    );
    if let Some(pid) = req.target_player_id {
        q.push_str(&format!("&target={pid}"));
    }
    if let Some(aid) = req.alias_id.filter(|&a| a > 0) {
        q.push_str(&format!("&alias_id={aid}"));
    }
    if req.hand_list.len() > 1 {
        const WINDOW_MAX: usize = 120;
        const HALF: usize = 60;
        let len = req.hand_list.len();
        let slice = if len <= WINDOW_MAX {
            &req.hand_list[..]
        } else if let Some(pos) = req.hand_list.iter().position(|&u| u == req.hand_uid) {
            let mut start = pos.saturating_sub(HALF);
            let end = (start + WINDOW_MAX).min(len);
            if end - start < WINDOW_MAX {
                start = end.saturating_sub(WINDOW_MAX);
            }
            &req.hand_list[start..end]
        } else {
            &req.hand_list[..WINDOW_MAX]
        };
        let csv: Vec<String> = slice.iter().map(|u| u.to_string()).collect();
        q.push_str("&hands=");
        q.push_str(&csv.join(","));
    }

    let resolved_db_path = req
        .db_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            state
                .active_db()
                .ok()
                .map(|(p, _)| crate::dto::strip_windows_unc_prefix_str(&p.display().to_string()))
        });
    if let Some(ref dp) = resolved_db_path {
        q.push_str("&db_path=");
        q.push_str(&url_encode_win_param(dp));
    }

    let title = req
        .title
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("Bulochka-h5 · #{}", req.hand_uid));

    if let Some(host) = state.window_host() {
        let req_host = crate::state::OpenHandWindowRequest {
            url_query: q.clone(),
            title,
            mode: mode.to_string(),
            width,
            height,
            min_width,
            min_height,
        };
        let win_id = tokio::task::spawn_blocking(move || host.open_hand_window(req_host))
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))?
            .map_err(|e| ApiError::internal(format!("failed to open hand window: {e}")))?;
        return Ok(Json(OpenHandWindowApiResponse {
            ok: true,
            native: true,
            window_id: Some(win_id),
            query: q,
            width,
            height,
        }));
    }

    Ok(Json(OpenHandWindowApiResponse {
        ok: true,
        native: false,
        window_id: None,
        query: q,
        width,
        height,
    }))
}

pub async fn open_popup_window(
    State(state): State<Arc<AppState>>,
    Json(req): Json<OpenPopupWindowApiRequest>,
) -> ApiResult<Json<OpenHandWindowApiResponse>> {
    if req.popup_id <= 0 {
        return Err(ApiError::bad_request("popup_id must be positive"));
    }
    let width = 1160u32;
    let height = 760u32;
    let min_width = 680u32;
    let min_height = 480u32;

    let mut q = format!("popout=popup&popup_id={}", req.popup_id);
    if let Some(ref pid_str) = req.page_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        q.push_str("&page_id=");
        q.push_str(&url_encode_win_param(pid_str));
    }
    if let Some(ref sk) = req
        .subject_kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        q.push_str("&subject_kind=");
        q.push_str(&url_encode_win_param(sk));
    }
    if let Some(pid) = req.player_id {
        q.push_str(&format!("&player_id={pid}"));
    }
    if let Some(aid) = req.alias_id {
        q.push_str(&format!("&alias_id={aid}"));
    }
    if let Some(cid) = req.cohort_id {
        q.push_str(&format!("&cohort_id={cid}"));
    }
    if let Some(ref lbl) = req
        .subject_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let trunc: String = lbl.chars().take(128).collect();
        q.push_str("&subject_label=");
        q.push_str(&url_encode_win_param(&trunc));
    }
    if let Some(ref fjson) = req
        .filter_json
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if fjson.len() > 4096 {
            return Err(ApiError::bad_request("filter_json exceeds 4096 bytes"));
        }
        q.push_str("&filter_json=");
        q.push_str(&url_encode_win_param(fjson));
    }
    let resolved_db_path = req
        .db_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            state
                .active_db()
                .ok()
                .map(|(p, _)| crate::dto::strip_windows_unc_prefix_str(&p.display().to_string()))
        });
    if let Some(ref dp) = resolved_db_path {
        q.push_str("&db_path=");
        q.push_str(&url_encode_win_param(dp));
    }
    if let Some(zm) = req
        .zoom_mode
        .as_deref()
        .map(str::trim)
        .filter(|m| matches!(*m, "fit" | "fit-width"))
    {
        q.push_str(&format!("&zoom={zm}"));
    } else if let Some(raw_z) = req.zoom.filter(|z| z.is_finite() && *z > 0.0) {
        let scaled = if raw_z > 10.0 { raw_z / 100.0 } else { raw_z };
        let z = (scaled.clamp(0.50, 1.40) * 100.0).round() / 100.0;
        q.push_str(&format!("&zoom={z:.2}"));
    }

    let title = req
        .title
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if let Some(ref lbl) = req.subject_label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                format!("Bulochka-h5 · Popup · {lbl}")
            } else {
                format!("Bulochka-h5 · Popup #{}", req.popup_id)
            }
        });

    if let Some(host) = state.window_host() {
        let req_host = crate::state::OpenHandWindowRequest {
            url_query: q.clone(),
            title,
            mode: "popup".to_string(),
            width,
            height,
            min_width,
            min_height,
        };
        let win_id = tokio::task::spawn_blocking(move || host.open_hand_window(req_host))
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))?
            .map_err(|e| ApiError::internal(format!("failed to open popup window: {e}")))?;
        return Ok(Json(OpenHandWindowApiResponse {
            ok: true,
            native: true,
            window_id: Some(win_id),
            query: q,
            width,
            height,
        }));
    }

    Ok(Json(OpenHandWindowApiResponse {
        ok: true,
        native: false,
        window_id: None,
        query: q,
        width,
        height,
    }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct OpenBulochkaAskWindowApiRequest {
    pub src: Option<String>,
    pub hand_uid: Option<u64>,
    pub target_player_id: Option<u64>,
    pub alias_id: Option<i64>,
    pub cabinet_hand_id: Option<String>,
    pub study_eval_key: Option<String>,
    pub focus_dec_index: Option<i32>,
    pub db_path: Option<String>,
    pub title: Option<String>,
}

pub async fn open_bulochka_ask_window(
    State(state): State<Arc<AppState>>,
    Json(req): Json<OpenBulochkaAskWindowApiRequest>,
) -> ApiResult<Json<OpenHandWindowApiResponse>> {
    let raw_src = req.src.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let cab_id = req
        .cabinet_hand_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let study_key = req
        .study_eval_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let src = match raw_src {
        Some("cabinet") => "cabinet",
        Some("study") => "study",
        Some("local") => "local",
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unsupported bulochka ask window src: {other}"
            )));
        }
        None if cab_id.is_some() => "cabinet",
        None if study_key.is_some() => "study",
        None => "local",
    };

    let mut q = format!("popout=bulochka-ask&src={src}");
    match src {
        "cabinet" => {
            let id = cab_id.ok_or_else(|| {
                ApiError::bad_request("cabinet_hand_id is required when src=cabinet")
            })?;
            q.push_str("&cab_id=");
            q.push_str(&url_encode_win_param(id));
            if let Some(uid) = req.hand_uid.filter(|&u| u > 0) {
                q.push_str(&format!("&hand_uid={uid}"));
            }
        }
        "study" => {
            let key = study_key.ok_or_else(|| {
                ApiError::bad_request("study_eval_key is required when src=study")
            })?;
            q.push_str("&eval_key=");
            q.push_str(&url_encode_win_param(key));
            if let Some(uid) = req.hand_uid.filter(|&u| u > 0) {
                q.push_str(&format!("&hand_uid={uid}"));
            }
        }
        _ => {
            let uid = req.hand_uid.filter(|&u| u > 0).ok_or_else(|| {
                ApiError::bad_request("positive hand_uid is required when src=local")
            })?;
            q.push_str(&format!("&hand_uid={uid}"));
        }
    }

    if let Some(pid) = req.target_player_id.filter(|&p| p > 0) {
        q.push_str(&format!("&target={pid}"));
    }
    if let Some(aid) = req.alias_id.filter(|&a| a > 0) {
        q.push_str(&format!("&alias={aid}"));
    }
    if let Some(fd) = req.focus_dec_index.filter(|&d| d >= 0) {
        q.push_str(&format!("&focus_dec={fd}"));
    }

    let resolved_db_path = req
        .db_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            state
                .active_db()
                .ok()
                .map(|(p, _)| crate::dto::strip_windows_unc_prefix_str(&p.display().to_string()))
        });
    if let Some(ref dp) = resolved_db_path {
        q.push_str("&db_path=");
        q.push_str(&url_encode_win_param(dp));
    }

    let (width, height, min_width, min_height) = (780u32, 820u32, 480u32, 420u32);
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| "Bulochka-h5 · Спросить Булочку".to_string());

    if let Some(host) = state.window_host() {
        let req_host = crate::state::OpenHandWindowRequest {
            url_query: q.clone(),
            title,
            mode: "bulochka_ask".to_string(),
            width,
            height,
            min_width,
            min_height,
        };
        let win_id = tokio::task::spawn_blocking(move || host.open_hand_window(req_host))
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))?
            .map_err(|e| {
                ApiError::internal(format!("failed to open bulochka ask window: {e}"))
            })?;
        return Ok(Json(OpenHandWindowApiResponse {
            ok: true,
            native: true,
            window_id: Some(win_id),
            query: q,
            width,
            height,
        }));
    }

    Ok(Json(OpenHandWindowApiResponse {
        ok: true,
        native: false,
        window_id: None,
        query: q,
        width,
        height,
    }))
}

#[derive(Deserialize)]
pub struct PinWindowRequest {
    pub always_on_top: bool,
}

pub async fn pin_detached_window(
    State(state): State<Arc<AppState>>,
    AxumPath(window_id): AxumPath<u64>,
    Json(req): Json<PinWindowRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    if let Some(host) = state.window_host() {
        let always_on_top = req.always_on_top;
        tokio::task::spawn_blocking(move || host.set_window_always_on_top(window_id, always_on_top))
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))?
            .map_err(|e| ApiError::internal(format!("pin window failed: {e}")))?;
        return Ok(Json(serde_json::json!({
            "ok": true,
            "window_id": window_id,
            "always_on_top": req.always_on_top
        })));
    }
    Ok(Json(serde_json::json!({
        "ok": false,
        "native": false
    })))
}

#[derive(Deserialize)]
pub struct ResizeWindowRequest {
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub auto_fit: bool,
}

pub async fn resize_detached_window(
    State(state): State<Arc<AppState>>,
    AxumPath(window_id): AxumPath<u64>,
    Json(req): Json<ResizeWindowRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let w = req.width.clamp(340, 3200);
    let h = req.height.clamp(360, 2000);
    let sanitized_mode = req.mode.and_then(|m| match m.as_str() {
        "plain" | "table" | "both" | "popup" => Some(m),
        _ => None,
    });
    if let Some(host) = state.window_host() {
        let auto_fit = req.auto_fit;
        tokio::task::spawn_blocking(move || host.resize_window(window_id, w, h, sanitized_mode, auto_fit))
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))?
            .map_err(|e| ApiError::internal(format!("resize window failed: {e}")))?;
        return Ok(Json(serde_json::json!({
            "ok": true,
            "window_id": window_id,
            "width": w,
            "height": h
        })));
    }
    Ok(Json(serde_json::json!({
        "ok": false,
        "native": false
    })))
}

fn normalize_app_zoom(raw: f64) -> Option<f64> {
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    let clamped = raw.clamp(0.50, 2.00);
    Some((clamped * 100.0).round() / 100.0)
}

pub async fn get_window_zoom(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<serde_json::Value>> {
    if let Some(host) = state.window_host() {
        let zoom = normalize_app_zoom(host.get_main_zoom()).unwrap_or(1.0);
        return Ok(Json(serde_json::json!({
            "ok": true,
            "native": true,
            "zoom": zoom
        })));
    }
    let zoom = tokio::task::spawn_blocking(move || -> ApiResult<f64> {
        let cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        let stored = cfg
            .get_setting(pd_storage::SETTING_UI_PREFS)?
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|v| v.get("app_zoom").and_then(|z| z.as_f64()))
            .and_then(normalize_app_zoom)
            .unwrap_or(1.0);
        Ok(stored)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(serde_json::json!({
        "ok": true,
        "native": false,
        "zoom": zoom
    })))
}

#[derive(Deserialize)]
pub struct SetWindowZoomRequest {
    pub zoom: f64,
}

pub async fn set_window_zoom(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SetWindowZoomRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let Some(z) = normalize_app_zoom(req.zoom) else {
        return Err(ApiError::bad_request(
            "zoom must be a positive finite number",
        ));
    };
    if let Some(host) = state.window_host() {
        let actual = tokio::task::spawn_blocking(move || host.set_main_zoom(z))
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))?
            .map_err(|e| ApiError::internal(format!("set main zoom failed: {e}")))?;
        let norm = normalize_app_zoom(actual).unwrap_or(z);
        return Ok(Json(serde_json::json!({
            "ok": true,
            "native": true,
            "zoom": norm
        })));
    }
    let saved = tokio::task::spawn_blocking(move || -> ApiResult<f64> {
        let mut cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        let mut map: serde_json::Map<String, serde_json::Value> = cfg
            .get_setting(pd_storage::SETTING_UI_PREFS)?
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if (z - 1.0).abs() < 0.005 {
            map.remove("app_zoom");
        } else {
            map.insert("app_zoom".to_string(), serde_json::json!(z));
        }
        let raw = serde_json::to_string(&serde_json::Value::Object(map))?;
        if raw.len() <= 256 * 1024 {
            cfg.set_setting(pd_storage::SETTING_UI_PREFS, &raw)?;
        }
        Ok(z)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(serde_json::json!({
        "ok": true,
        "native": false,
        "zoom": saved
    })))
}

// ============================================================================
// Universal Raw Hand History Exporter (Verbatim Raw OR Synthesized PokerStars HH)
// ============================================================================

fn fmt_chips_export(units: i64) -> String {
    let v = units_to_f64(units.max(0));
    if (v - v.round()).abs() < 1e-4 {
        format!("{:.0}", v.round())
    } else {
        let s = format!("{v:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub(crate) fn cash_currency_ps(c: Currency) -> (&'static str, &'static str) {
    match c {
        Currency::Eur => ("€", "EUR"),
        Currency::Gbp => ("£", "GBP"),
        Currency::Cny => ("¥", "CNY"),
        Currency::Cad => ("$", "CAD"),
        Currency::Brl => ("R$", "BRL"),
        Currency::Rub => ("₽", "RUB"),
        // Avoid `₮` in `PokerStars Hand #` headers so PokerStars/GTO Wizard parsers accept it cleanly.
        Currency::Usd | Currency::Usdt | Currency::Other | Currency::Chips => ("$", "USD"),
    }
}

fn fmt_export_amt(units: i64, is_chips: bool, cash_sym: &str) -> String {
    if is_chips {
        fmt_chips_export(units)
    } else {
        format!("{cash_sym}{:.2}", units_to_f64(units.max(0)))
    }
}

fn fmt_cards_ps(raw: &[u8], len: usize) -> String {
    let mut parts = Vec::with_capacity(len);
    for &b in raw.iter().take(len) {
        let c = Card(b);
        if c.is_valid() {
            parts.push(c.to_string());
        }
    }
    parts.join(" ")
}

fn roman_level_ps(lvl: i16) -> String {
    let n = lvl.clamp(1, 399) as u32;
    let table = [
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut rem = n;
    let mut out = String::new();
    for (v, s) in table {
        while rem >= v {
            out.push_str(s);
            rem -= v;
        }
    }
    out
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportHhOptions {
    pub force_ps_format: bool,
    pub anonymize: bool,
}

fn compute_synth_hand_id(h: &HandRec, room_hand_id_num: u64) -> u64 {
    if Room::from_u8(h.room_id) == Room::PokerStars && room_hand_id_num > 0 {
        return room_hand_id_num;
    }
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(h.dedup_key.to_le_bytes());
    hasher.update([h.room_id, h.n_players, h.game_type, h.format, h.board_lens[0]]);
    hasher.update(h.timestamp_utc.to_le_bytes());
    hasher.update(h.sb_units.to_le_bytes());
    hasher.update(h.bb_units.to_le_bytes());
    hasher.update(h.boards);
    hasher.update(room_hand_id_num.to_le_bytes());
    if h.dedup_key == 0 {
        hasher.update(h.hand_uid.to_le_bytes());
    }
    let digest = hasher.finalize();
    let v = u64::from_le_bytes(digest[..8].try_into().unwrap());
    10_000_000_000u64 + (v % 89_999_999_999_000u64)
}

fn anonymize_fallback_raw_hh(raw: &str, hero_nick: Option<&str>) -> String {
    let want_hero = hero_nick.map(str::trim).filter(|s| !s.is_empty());
    let mut seen: HashSet<String> = HashSet::new();
    let mut seat_names: Vec<String> = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("Seat ") else {
            continue;
        };
        let Some((_, after_colon)) = rest.split_once(": ") else {
            continue;
        };
        if let Some((name, _)) = after_colon.rsplit_once(" (") {
            let clean = name.trim();
            if !clean.is_empty() && seen.insert(clean.to_string()) {
                seat_names.push(clean.to_string());
            }
        }
    }
    if seat_names.is_empty() {
        return raw.to_string();
    }
    let hero_idx = want_hero
        .and_then(|hn| seat_names.iter().position(|n| n.eq_ignore_ascii_case(hn)))
        .or_else(|| {
            raw.lines().find_map(|line| {
                let rest = line.trim().strip_prefix("Dealt to ")?;
                let (name, _) = rest.split_once(" [")?;
                seat_names.iter().position(|n| n.eq_ignore_ascii_case(name.trim()))
            })
        });
    let mut villain_seq = 0usize;
    let mut mapping: Vec<(String, String)> = Vec::with_capacity(seat_names.len());
    for (idx, name) in seat_names.into_iter().enumerate() {
        let alias = if Some(idx) == hero_idx {
            "Hero".to_string()
        } else {
            villain_seq += 1;
            format!("Villain_{villain_seq}")
        };
        mapping.push((name, alias));
    }
    // Replace longer names first so short substrings cannot corrupt longer names.
    mapping.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    let mut out = raw.to_string();
    for (orig, alias) in &mapping {
        out = out.replace(&format!(": {orig} ("), &format!(": {alias} ("));
        out = out.replace(&format!("Dealt to {orig} ["), &format!("Dealt to {alias} ["));
        out = out.replace(&format!("returned to {orig}"), &format!("returned to {alias}"));
        for line_pref in [
            format!("{orig}: "),
            format!("{orig} collected"),
            format!("{orig} won"),
        ] {
            let rep = line_pref.replacen(orig, alias, 1);
            out = out.replace(&line_pref, &rep);
        }
        out = out.replace(&format!(": {orig} "), &format!(": {alias} "));
    }
    out
}

/// Formats a raw HH string (e.g. from `bulochka_cabinet`) under `opts`: verbatim if
/// `!opts.force_ps_format && !opts.anonymize`, or converted to PokerStars HH / anonymized (`Hero` / `Villain_1..N`).
pub fn format_raw_hh_with_options(
    raw: &str,
    hero_nick: Option<&str>,
    opts: ExportHhOptions,
) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    if !opts.force_ps_format && !opts.anonymize {
        return raw.to_string();
    }
    let want_hero = hero_nick.map(str::trim).filter(|s| !s.is_empty());
    if let Ok(parsed) = pd_parsers::parse_hand_auto(raw) {
        let orig_names: HashMap<u8, String> = parsed
            .seats
            .iter()
            .map(|s| {
                let clean = s.player_name.replace(['\r', '\n', ':'], "_").trim().to_string();
                (s.seat_no, clean)
            })
            .collect();
        let hero_seat_no = want_hero
            .and_then(|hn| {
                parsed
                    .seats
                    .iter()
                    .find(|s| s.player_name.trim().eq_ignore_ascii_case(hn))
                    .map(|s| s.seat_no)
            })
            .or_else(|| parsed.seats.iter().find(|s| s.is_hero).map(|s| s.seat_no))
            .or_else(|| {
                parsed
                    .seats
                    .iter()
                    .find(|s| !s.hole_cards.is_empty())
                    .map(|s| s.seat_no)
            });
        let tour_hash = parsed
            .tournament_id
            .as_deref()
            .map(|tid| pd_model::compute_tournament_hash(parsed.room, tid))
            .unwrap_or(0);
        let room_hid_num = parsed
            .room_hand_id
            .trim()
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .parse::<u64>()
            .unwrap_or(0);
        if let Ok(ch) = pd_model::canonicalize_and_verify(parsed, 0, 1) {
            let raw_players: Vec<PlayerHandRec> = ch.players.iter().map(|cp| cp.rec).collect();
            let mut players_sorted = raw_players.clone();
            players_sorted.sort_by_key(|p| p.seat_no);
            let mut seat_name: HashMap<u8, String> = HashMap::new();
            let mut used_names: HashSet<String> = HashSet::new();
            let mut v_idx = 0usize;
            for p in &players_sorted {
                let mut nm = if opts.anonymize {
                    if hero_seat_no.is_some_and(|hs| p.seat_no == hs) {
                        "Hero".to_string()
                    } else {
                        v_idx += 1;
                        format!("Villain_{v_idx}")
                    }
                } else {
                    let base = orig_names
                        .get(&p.seat_no)
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("Player_{}", p.seat_no));
                    if used_names.insert(base.clone()) {
                        base
                    } else {
                        format!("{base}_{}", p.seat_no.max(1))
                    }
                };
                if nm.is_empty() {
                    nm = format!("Player_{}", p.seat_no.max(1));
                }
                seat_name.insert(p.seat_idx, nm);
            }
            let deal_seat = select_deal_seat_for_export(&players_sorted, hero_seat_no);
            let export_hand_id = compute_synth_hand_id(&ch.hand_rec, room_hid_num);
            let tour_id = if tour_hash != 0 {
                100_000_000u64 + (tour_hash % 8_900_000_000u64)
            } else {
                900_000_000u64 + ((ch.hand_rec.buyin_cents.max(0) as u64) % 997)
            };
            return synthesize_ps_hh_core(
                &ch.hand_rec,
                &ch.events,
                &raw_players,
                &players_sorted,
                export_hand_id,
                tour_id,
                &seat_name,
                deal_seat,
            );
        }
    }
    if opts.anonymize {
        anonymize_fallback_raw_hh(raw, want_hero)
    } else {
        raw.to_string()
    }
}

/// Converts any raw HH text into an anonymized PokerStars-compatible hand history (`Hero` / `Villain_1..N`).
pub fn anonymize_raw_hh_text(raw: &str, hero_nick: Option<&str>) -> String {
    format_raw_hh_with_options(
        raw,
        hero_nick,
        ExportHhOptions {
            force_ps_format: false,
            anonymize: true,
        },
    )
}

/// Builds a copy-ready raw hand history string: returns stored verbatim `raw_text`
/// when present and compatible with options, or synthesizes a clean PokerStars HH for
/// Cash/Tournament and NLH/PLO4/5/6/ShortDeck.
pub fn build_export_hh(
    db: &Database,
    stored: &StoredHand,
    target_player_id: Option<u64>,
) -> String {
    build_export_hh_with_options(db, stored, target_player_id, ExportHhOptions::default())
}

pub fn build_export_hh_with_options(
    db: &Database,
    stored: &StoredHand,
    target_player_id: Option<u64>,
    opts: ExportHhOptions,
) -> String {
    if !opts.force_ps_format && !opts.anonymize && !stored.raw_text.trim().is_empty() {
        return stored.raw_text.clone();
    }

    let h = &stored.hand;
    let mut players_sorted = stored.players.clone();
    players_sorted.sort_by_key(|p| p.seat_no);

    let target_seat_no = target_player_id
        .and_then(|pid| players_sorted.iter().find(|p| p.player_id == pid))
        .map(|p| p.seat_no);
    let deal_seat = select_deal_seat_for_export(&players_sorted, target_seat_no);

    let hero_seat_idx = if opts.anonymize {
        target_player_id
            .and_then(|pid| players_sorted.iter().find(|p| p.player_id == pid))
            .or_else(|| {
                players_sorted
                    .iter()
                    .find(|p| (p.preflop_flags & pf_flags::IS_HERO) != 0)
            })
            .or(deal_seat)
            .map(|p| p.seat_idx)
    } else {
        None
    };

    let mut seat_name: HashMap<u8, String> = HashMap::new();
    if opts.anonymize {
        let mut villain_idx = 0usize;
        for p in &players_sorted {
            let clean = if hero_seat_idx == Some(p.seat_idx) {
                "Hero".to_string()
            } else {
                villain_idx += 1;
                format!("Villain_{villain_idx}")
            };
            seat_name.insert(p.seat_idx, clean);
        }
    } else {
        let mut used_names: HashSet<String> = HashSet::new();
        for p in &players_sorted {
            let raw_name = db
                .player_name_owned(p.player_id)
                .map(|(_, n)| n)
                .unwrap_or_else(|| format!("Player_{}", p.player_id));
            let clean = raw_name.replace(['\r', '\n', ':'], "_").trim().to_string();
            let mut clean = if clean.is_empty() {
                format!("Player_{}", p.player_id)
            } else {
                clean
            };
            if !used_names.insert(clean.clone()) {
                clean = format!("{clean}_{}", p.seat_no.max(1));
            }
            seat_name.insert(p.seat_idx, clean);
        }
    }

    let export_hand_id = compute_synth_hand_id(h, stored.room_hand_id_num);
    let tour_hash = db
        .segment_by_id(stored.segment_id)
        .map(|seg| seg.tournament_hash(stored.local_idx))
        .unwrap_or(0);
    let tour_id = if tour_hash != 0 {
        100_000_000u64 + (tour_hash % 8_900_000_000u64)
    } else {
        900_000_000u64 + ((h.upload_id as u64) * 1000) + ((h.buyin_cents.max(0) as u64) % 997)
    };

    synthesize_ps_hh_core(
        h,
        &stored.events,
        &stored.players,
        &players_sorted,
        export_hand_id,
        tour_id,
        &seat_name,
        deal_seat,
    )
}

#[allow(clippy::too_many_arguments)]
fn synthesize_ps_hh_core(
    h: &HandRec,
    events: &[EventV2Rec],
    raw_players: &[PlayerHandRec],
    players_sorted: &[PlayerHandRec],
    export_hand_id: u64,
    tour_id: u64,
    seat_name: &HashMap<u8, String>,
    deal_seat: Option<&PlayerHandRec>,
) -> String {
    let game_type = GameType::from_u8(h.game_type);
    let format = GameFormat::from_u8(h.format);
    let currency = Currency::from_u8(h.currency);
    let is_tournament = format.is_tournament() || h.buyin_cents > 0;
    let is_chips = is_tournament || currency == Currency::Chips;
    let (cash_sym, cash_iso) = cash_currency_ps(currency);

    let game_label = match game_type {
        GameType::Nlh => "Hold'em No Limit",
        GameType::Plo4 => "Omaha Pot Limit",
        GameType::Plo5 => "5 Card Omaha Pot Limit",
        GameType::Plo6 => "6 Card Omaha Pot Limit",
        GameType::ShortDeck => "6+ Hold'em No Limit",
    };

    let dt = DateTime::<Utc>::from_timestamp(h.timestamp_utc.max(1_577_836_800), 0)
        .unwrap_or_else(Utc::now);
    let ts_utc = dt.format("%Y/%m/%d %H:%M:%S UTC");
    let sb_units = h.sb_units.max(0);
    let bb_units = h.bb_units.max(1);
    let table_max = h.table_max.max(h.n_players).clamp(2, 10);
    let btn_seat_no = players_sorted
        .iter()
        .find(|p| p.seat_no == h.button_seat || p.position == Position::Btn as u8)
        .map(|p| p.seat_no.max(1))
        .unwrap_or_else(|| h.button_seat.max(1));

    let mut out = String::with_capacity(1600);
    if is_tournament {
        let lvl = roman_level_ps(h.tournament_level.max(1));
        let is_pko = h.has_bounty();
        let bi_cur = Currency::from_u8(h.buyin_currency);
        let (bi_sym, bi_iso) = cash_currency_ps(bi_cur);
        let buyin_clause = if h.buyin_cents > 0 {
            // Split in integer cents so re-import always sums back to h.buyin_cents cleanly.
            let total = h.buyin_cents as i64;
            let rake = total / 10;
            let rest = total - rake;
            let cs = |c: i64| format!("{bi_sym}{}.{:02}", c / 100, c % 100);
            if is_pko {
                let half = rest / 2;
                format!("{}+{}+{} {bi_iso} ", cs(half), cs(rest - half), cs(rake))
            } else {
                format!("{}+{} {bi_iso} ", cs(rest), cs(rake))
            }
        } else if h.buyin_is_known() {
            format!("Freeroll {bi_iso} ")
        } else {
            String::new()
        };
        let _ = writeln!(
            &mut out,
            "PokerStars Hand #{export_hand_id}: Tournament #{tour_id}, {buyin_clause}{game_label} - Level {lvl} ({}/{}) - {ts_utc} [{ts_utc}]",
            fmt_chips_export(sb_units),
            fmt_chips_export(bb_units),
        );
        let _ = writeln!(
            &mut out,
            "Table '{tour_id} 1' {table_max}-max Seat #{btn_seat_no} is the button"
        );
    } else {
        let cash_tag = if currency == Currency::Chips {
            String::new()
        } else {
            format!(" {cash_iso}")
        };
        let _ = writeln!(
            &mut out,
            "PokerStars Hand #{export_hand_id}:  {game_label} ({}/{}{cash_tag}) - {ts_utc} [{ts_utc}]",
            fmt_export_amt(sb_units, is_chips, cash_sym),
            fmt_export_amt(bb_units, is_chips, cash_sym),
        );
        let _ = writeln!(
            &mut out,
            "Table 'Bulochka {export_hand_id}' {table_max}-max Seat #{btn_seat_no} is the button",
        );
    }

    for p in players_sorted {
        let nm = seat_name
            .get(&p.seat_idx)
            .map(String::as_str)
            .unwrap_or("Player");
        let stack_s = fmt_export_amt(p.starting_stack.max(1), is_chips, cash_sym);
        if p.bounty_units > 0 {
            let _ = writeln!(
                &mut out,
                "Seat {}: {nm} ({stack_s} in chips, ${:.2} bounty)",
                p.seat_no.max(1),
                units_to_f64(p.bounty_units)
            );
        } else {
            let _ = writeln!(&mut out, "Seat {}: {nm} ({stack_s} in chips)", p.seat_no.max(1));
        }
    }

    let mut cur_street_u8: u8 = 0;
    let mut hole_cards_emitted = false;
    let mut flop_emitted = false;
    let mut turn_emitted = false;
    let mut river_emitted = false;
    let mut sd_emitted = false;
    let mut cur_bet: i64 = 0;
    let mut total_collected: i64 = 0;
    let mut winners_by_seat: HashMap<u8, i64> = HashMap::new();
    let mut folded_street: HashMap<u8, u8> = HashMap::new();
    let mut showed_seats: HashSet<u8> = HashSet::new();
    let board_len = h.board_lens[0] as usize;

    let emit_hole_cards = |out: &mut String, emitted: &mut bool| {
        if !*emitted {
            *emitted = true;
            let _ = writeln!(out, "*** HOLE CARDS ***");
            if let Some(hero) = deal_seat {
                if let Some(hname) = seat_name.get(&hero.seat_idx) {
                    let cs = fmt_cards_ps(&hero.hole_cards, (hero.hole_len as usize).min(6));
                    if !cs.is_empty() {
                        let _ = writeln!(out, "Dealt to {hname} [{cs}]");
                    }
                }
            }
        }
    };

    for ev in events {
        let act = ActionKind::from_u8(ev.action);
        let st = ev.street;
        if st == Street::Meta as u8
            && !matches!(
                act,
                ActionKind::UncalledReturn
                    | ActionKind::Collect
                    | ActionKind::CashOut
                    | ActionKind::Show
                    | ActionKind::Muck
            )
        {
            continue;
        }
        let nm = seat_name
            .get(&ev.actor_seat)
            .map(String::as_str)
            .unwrap_or("Player");
        let is_ai = (ev.flags & ev_flags::STRICT_ALLIN) != 0
            || (ev.own_stack_before > 0 && ev.amount >= ev.own_stack_before && act.is_decision());
        let ai_suffix = if is_ai { " and is all-in" } else { "" };

        if !act.is_post() && act != ActionKind::SplashDrop && st < 4 && !hole_cards_emitted {
            emit_hole_cards(&mut out, &mut hole_cards_emitted);
        }
        if st < 4 {
            if st >= 1 && !flop_emitted && board_len >= 3 {
                emit_hole_cards(&mut out, &mut hole_cards_emitted);
                flop_emitted = true;
                cur_street_u8 = 1;
                cur_bet = 0;
                let _ = writeln!(&mut out, "*** FLOP *** [{}]", fmt_cards_ps(&h.boards[0..3], 3));
            }
            if st >= 2 && !turn_emitted && board_len >= 4 {
                turn_emitted = true;
                cur_street_u8 = 2;
                cur_bet = 0;
                let _ = writeln!(
                    &mut out,
                    "*** TURN *** [{}] [{}]",
                    fmt_cards_ps(&h.boards[0..3], 3),
                    fmt_cards_ps(&h.boards[3..4], 1)
                );
            }
            if st >= 3 && !river_emitted && board_len >= 5 {
                river_emitted = true;
                cur_street_u8 = 3;
                cur_bet = 0;
                let _ = writeln!(
                    &mut out,
                    "*** RIVER *** [{}] [{}]",
                    fmt_cards_ps(&h.boards[0..4], 4),
                    fmt_cards_ps(&h.boards[4..5], 1)
                );
            }
        }
        if st == 4 && !sd_emitted && matches!(act, ActionKind::Show | ActionKind::Muck) {
            sd_emitted = true;
            let _ = writeln!(&mut out, "*** SHOW DOWN ***");
        }

        let amt_s = fmt_export_amt(ev.amount, is_chips, cash_sym);
        match act {
            ActionKind::PostAnte => {
                let _ = writeln!(&mut out, "{nm}: posts the ante {amt_s}");
            }
            ActionKind::PostSb => {
                let _ = writeln!(&mut out, "{nm}: posts small blind {amt_s}{ai_suffix}");
                if ev.total_street_bet > cur_bet {
                    cur_bet = ev.total_street_bet;
                }
            }
            ActionKind::PostBb => {
                let _ = writeln!(&mut out, "{nm}: posts big blind {amt_s}{ai_suffix}");
                if ev.total_street_bet > cur_bet {
                    cur_bet = ev.total_street_bet;
                }
            }
            ActionKind::PostStraddle => {
                let _ = writeln!(&mut out, "{nm}: posts straddle {amt_s}{ai_suffix}");
                if ev.total_street_bet > cur_bet {
                    cur_bet = ev.total_street_bet;
                }
            }
            ActionKind::PostDead | ActionKind::PostAutoAllin => {
                let _ = writeln!(&mut out, "{nm}: posts small & big blinds {amt_s}{ai_suffix}");
                if ev.total_street_bet > cur_bet {
                    cur_bet = ev.total_street_bet;
                }
            }
            ActionKind::Fold => {
                folded_street.insert(ev.actor_seat, st);
                let _ = writeln!(&mut out, "{nm}: folds");
            }
            ActionKind::Check => {
                let _ = writeln!(&mut out, "{nm}: checks");
            }
            ActionKind::Call => {
                let _ = writeln!(&mut out, "{nm}: calls {amt_s}{ai_suffix}");
            }
            ActionKind::Bet => {
                cur_bet = ev.total_street_bet.max(ev.amount);
                let _ = writeln!(&mut out, "{nm}: bets {amt_s}{ai_suffix}");
            }
            ActionKind::Raise | ActionKind::AllIn => {
                let to_amt = ev.total_street_bet.max(ev.amount);
                if cur_bet == 0 && cur_street_u8 > 0 {
                    cur_bet = to_amt;
                    let _ = writeln!(&mut out, "{nm}: bets {amt_s}{ai_suffix}");
                } else {
                    // PokerStars `raises X to Y`: X is the raise size over the bet faced, not the
                    // chips committed by this action (those include blinds / earlier bets).
                    let inc = if to_amt > cur_bet { to_amt - cur_bet } else { ev.amount.min(to_amt) };
                    cur_bet = cur_bet.max(to_amt);
                    let _ = writeln!(
                        &mut out,
                        "{nm}: raises {} to {}{ai_suffix}",
                        fmt_export_amt(inc, is_chips, cash_sym),
                        fmt_export_amt(to_amt, is_chips, cash_sym)
                    );
                }
            }
            ActionKind::UncalledReturn => {
                let _ = writeln!(&mut out, "Uncalled bet ({amt_s}) returned to {nm}");
            }
            ActionKind::Show => {
                if let Some(p) = raw_players.iter().find(|p| p.seat_idx == ev.actor_seat) {
                    let n = (p.hole_len as usize).min(6);
                    if n > 0 {
                        showed_seats.insert(ev.actor_seat);
                        let _ = writeln!(&mut out, "{nm}: shows [{}]", fmt_cards_ps(&p.hole_cards, n));
                    }
                }
            }
            ActionKind::Muck => {
                let _ = writeln!(&mut out, "{nm}: mucks hand");
            }
            ActionKind::Collect | ActionKind::CashOut => {
                total_collected += ev.amount.max(0);
                *winners_by_seat.entry(ev.actor_seat).or_insert(0) += ev.amount.max(0);
                let _ = writeln!(&mut out, "{nm} collected {amt_s} from pot");
            }
            _ => {}
        }
    }

    emit_hole_cards(&mut out, &mut hole_cards_emitted);
    let _ = writeln!(&mut out, "*** SUMMARY ***");
    let splash_fee_units = (-h.splash_units).max(0);
    let total_pot_units = (total_collected + h.rake_units.max(0) + splash_fee_units).max(bb_units);
    let _ = writeln!(
        &mut out,
        "Total pot {} | Rake {}",
        fmt_export_amt(total_pot_units, is_chips, cash_sym),
        fmt_export_amt(h.rake_units.max(0), is_chips, cash_sym)
    );
    if board_len >= 3 {
        let _ = writeln!(&mut out, "Board [{}]", fmt_cards_ps(&h.boards[0..board_len], board_len));
    }
    for p in players_sorted {
        let nm = seat_name
            .get(&p.seat_idx)
            .map(String::as_str)
            .unwrap_or("Player");
        let role = match Position::from_u8(p.position) {
            Position::Btn => " (button)",
            Position::Sb => " (small blind)",
            Position::Bb => " (big blind)",
            _ => "",
        };
        let n_hole = (p.hole_len as usize).min(6);
        if let Some(&won) = winners_by_seat.get(&p.seat_idx) {
            if showed_seats.contains(&p.seat_idx) && n_hole > 0 {
                let _ = writeln!(
                    &mut out,
                    "Seat {}: {nm}{role} showed [{}] and won ({})",
                    p.seat_no.max(1),
                    fmt_cards_ps(&p.hole_cards, n_hole),
                    fmt_export_amt(won, is_chips, cash_sym)
                );
            } else {
                let _ = writeln!(
                    &mut out,
                    "Seat {}: {nm}{role} collected ({})",
                    p.seat_no.max(1),
                    fmt_export_amt(won, is_chips, cash_sym)
                );
            }
        } else if let Some(&fst) = folded_street.get(&p.seat_idx) {
            let where_s = match fst {
                0 => "before Flop",
                1 => "on the Flop",
                2 => "on the Turn",
                _ => "on the River",
            };
            let _ = writeln!(&mut out, "Seat {}: {nm}{role} folded {where_s}", p.seat_no.max(1));
        } else if showed_seats.contains(&p.seat_idx) && n_hole > 0 {
            let _ = writeln!(
                &mut out,
                "Seat {}: {nm}{role} showed [{}] and lost",
                p.seat_no.max(1),
                fmt_cards_ps(&p.hole_cards, n_hole)
            );
        } else {
            let _ = writeln!(&mut out, "Seat {}: {nm}{role} mucked", p.seat_no.max(1));
        }
    }

    out
}

// ============================================================================
// Native Image Clipboard Helper (`POST /api/clipboard/image`)
// ============================================================================

#[derive(Deserialize)]
pub struct ClipboardImageRequest {
    pub width: u32,
    pub height: u32,
    pub rgba_base64: String,
    #[serde(default)]
    pub png_base64: Option<String>,
}

#[derive(Serialize)]
pub struct ClipboardImageResponse {
    pub ok: bool,
    pub unsupported: bool,
}

/// Builds a standard 32-bit `CF_DIB` (`BITMAPINFOHEADER` v3 + bottom-up BGRA pixels) buffer
/// suitable for `SetClipboardData(CF_DIB, ...)` across all Windows desktop apps.
pub(crate) fn build_cf_dib_v3(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let pixel_bytes = (width as usize) * (height as usize) * 4;
    debug_assert_eq!(rgba.len(), pixel_bytes);
    let mut dib = Vec::with_capacity(40 + pixel_bytes);

    // 40-byte BITMAPINFOHEADER
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight > 0 => bottom-up
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&[0u8; 16]); // biXPelsPerMeter, biYPelsPerMeter, biClrUsed, biClrImportant

    let row_bytes = (width as usize) * 4;
    for y in (0..height as usize).rev() {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        for px in row.chunks_exact(4) {
            dib.push(px[2]); // B
            dib.push(px[1]); // G
            dib.push(px[0]); // R
            dib.push(px[3]); // A
        }
    }
    dib
}

#[cfg(windows)]
fn write_image_to_windows_clipboard(dib: &[u8], png: Option<&[u8]>) -> bool {
    const CF_DIB: u32 = 8;
    const GMEM_MOVEABLE: u32 = 0x0002;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut std::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(u_format: u32, h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut std::ffi::c_void;
        fn GlobalLock(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn GlobalUnlock(h_mem: *mut std::ffi::c_void) -> i32;
        fn GlobalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }

    unsafe fn set_format(format: u32, data: &[u8]) -> bool {
        if data.is_empty() || format == 0 {
            return false;
        }
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len()) };
        if hmem.is_null() {
            return false;
        }
        let ptr = unsafe { GlobalLock(hmem) } as *mut u8;
        if ptr.is_null() {
            unsafe {
                let _ = GlobalFree(hmem);
            }
            return false;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(format, hmem).is_null() {
                let _ = GlobalFree(hmem);
                return false;
            }
        }
        true
    }

    let mut opened = false;
    for attempt in 0..5 {
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            opened = true;
            break;
        }
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
    if !opened {
        return false;
    }

    let ok = if unsafe { EmptyClipboard() } == 0 {
        false
    } else {
        let dib_ok = unsafe { set_format(CF_DIB, dib) };
        if dib_ok {
            if let Some(png_bytes) = png.filter(|b| !b.is_empty()) {
                let fmt_name: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];
                let png_fmt = unsafe { RegisterClipboardFormatW(fmt_name.as_ptr()) };
                if png_fmt != 0 {
                    let _ = unsafe { set_format(png_fmt, png_bytes) };
                }
            }
        }
        dib_ok
    };

    unsafe {
        let _ = CloseClipboard();
    }
    ok
}

pub async fn copy_clipboard_image(
    Json(req): Json<ClipboardImageRequest>,
) -> ApiResult<Json<ClipboardImageResponse>> {
    if !(1..=3000).contains(&req.width) || !(1..=5000).contains(&req.height) {
        return Err(ApiError::bad_request("invalid clipboard image dimensions"));
    }
    let expected_len = (req.width as usize)
        .checked_mul(req.height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| ApiError::bad_request("image dimensions overflow"))?;
    let rgba = B64
        .decode(req.rgba_base64.trim())
        .map_err(|e| ApiError::bad_request(format!("invalid rgba_base64: {e}")))?;
    if rgba.len() != expected_len {
        return Err(ApiError::bad_request(format!(
            "rgba byte length {} does not match {}x{}x4={}",
            rgba.len(),
            req.width,
            req.height,
            expected_len
        )));
    }
    let png_bytes = req
        .png_base64
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            B64.decode(s)
                .map_err(|e| ApiError::bad_request(format!("invalid png_base64: {e}")))
        })
        .transpose()?;

    #[cfg(windows)]
    {
        let dib = build_cf_dib_v3(req.width, req.height, &rgba);
        let ok = tokio::task::spawn_blocking(move || {
            write_image_to_windows_clipboard(&dib, png_bytes.as_deref())
        })
        .await
        .map_err(|e| ApiError::internal(format!("clipboard worker failed: {e}")))?;
        Ok(Json(ClipboardImageResponse {
            ok,
            unsupported: false,
        }))
    }
    #[cfg(not(windows))]
    {
        let _ = png_bytes;
        Ok(Json(ClipboardImageResponse {
            ok: false,
            unsupported: true,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_export_hh_roundtrips_cash_mtt_and_plo4_through_pokerstars_parser() {
        let tmp = std::env::temp_dir().join(format!("pd_export_hh_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let mut db = Database::open_or_create(&tmp).unwrap();

        let cash_src = "\
PokerStars Hand #1001:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 UTC\n\
Table 'Test' 6-max Seat #1 is the button\n\
Seat 1: HeroCash ($100.00 in chips)\n\
Seat 2: VillainSB ($100.00 in chips)\n\
Seat 3: VillainBB ($100.00 in chips)\n\
VillainSB: posts small blind $0.50\n\
VillainBB: posts big blind $1.00\n\
*** HOLE CARDS ***\n\
Dealt to HeroCash [Ah Kd]\n\
HeroCash: raises $1.50 to $2.50\n\
VillainSB: folds\n\
VillainBB: calls $1.50\n\
*** FLOP *** [As 7d 2c]\n\
VillainBB: checks\n\
HeroCash: bets $2.00\n\
VillainBB: folds\n\
Uncalled bet ($2.00) returned to HeroCash\n\
HeroCash collected $5.25 from pot\n\
*** SUMMARY ***\n\
Total pot $5.50 | Rake $0.25\n\
Board [As 7d 2c]\n";

        let mtt_src = "\
PokerStars Hand #1002: Tournament #9001, $50+$50+$9 USD Hold'em No Limit - Level V (100/200) - 2026/05/01 12:05:00 UTC\n\
Table '9001 1' 6-max Seat #1 is the button\n\
Seat 1: HeroMtt (20000 in chips, $50.00 bounty)\n\
Seat 2: OppSB (20000 in chips, $50.00 bounty)\n\
Seat 3: OppBB (20000 in chips, $50.00 bounty)\n\
HeroMtt: posts the ante 25\n\
OppSB: posts the ante 25\n\
OppBB: posts the ante 25\n\
OppSB: posts small blind 100\n\
OppBB: posts big blind 200\n\
*** HOLE CARDS ***\n\
Dealt to HeroMtt [Ac Kc]\n\
HeroMtt: raises 250 to 450\n\
OppSB: folds\n\
OppBB: calls 250\n\
*** FLOP *** [Kh 9d 4c]\n\
OppBB: checks\n\
HeroMtt: bets 350\n\
OppBB: folds\n\
Uncalled bet (350) returned to HeroMtt\n\
HeroMtt collected 1075 from pot\n\
*** SUMMARY ***\n\
Total pot 1075 | Rake 0\n\
Board [Kh 9d 4c]\n";

        let plo_src = "\
PokerStars Hand #1003:  Omaha Pot Limit (€0.50/€1.00 EUR) - 2026/05/01 12:10:00 UTC\n\
Table 'PloTable' 6-max Seat #1 is the button\n\
Seat 1: PloHero (€100.00 in chips)\n\
Seat 2: PloOpp (€100.00 in chips)\n\
PloHero: posts small blind €0.50\n\
PloOpp: posts big blind €1.00\n\
*** HOLE CARDS ***\n\
Dealt to PloHero [As Kd Qs Jd]\n\
PloHero: calls €0.50\n\
PloOpp: checks\n\
*** FLOP *** [Kh Qd 4s]\n\
PloOpp: checks\n\
PloHero: checks\n\
*** TURN *** [Kh Qd 4s] [2c]\n\
PloOpp: checks\n\
PloHero: checks\n\
*** RIVER *** [Kh Qd 4s 2c] [9h]\n\
PloOpp: checks\n\
PloHero: checks\n\
*** SHOW DOWN ***\n\
PloHero: shows [As Kd Qs Jd]\n\
PloOpp: shows [9s 9d 8c 7c]\n\
PloHero collected €1.90 from pot\n\
*** SUMMARY ***\n\
Total pot €2.00 | Rake €0.10\n\
Board [Kh Qd 4s 2c 9h]\n";

        let mut parsed_inputs = Vec::new();
        for (idx, src) in [cash_src, mtt_src, plo_src].into_iter().enumerate() {
            let mut raw = pd_parsers::parse_hand_auto(src).unwrap();
            raw.raw_text.clear();
            let mut ch = pd_model::canonicalize_and_verify(raw, 1, (idx + 1) as u32).unwrap();
            pd_equity::classify::enrich_hand(&mut ch);
            parsed_inputs.push(ch);
        }
        db.ingest_hands("no_raw.txt", parsed_inputs, vec![]).unwrap();

        for uid in 1..=3u64 {
            let stored = db.get_hand_by_uid(uid).unwrap().unwrap();
            assert!(stored.raw_text.is_empty());
            let hh = build_export_hh(&db, &stored, None);
            assert!(hh.starts_with("PokerStars Hand #"), "bad header for uid={uid}: {hh}");
            let parsed = pd_parsers::parse_hand_auto(&hh)
                .unwrap_or_else(|e| panic!("synthesized HH for uid={uid} failed to parse ({e:?}):\n{hh}"));
            assert_eq!(parsed.seats.len(), stored.players.len());
            assert_eq!(parsed.game_type, GameType::from_u8(stored.hand.game_type));
        }

        // Regression: --no-raw $0 known freeroll & unknown-buyin tournaments must NOT emit fake $0.90+$0.10
        let mut free_raw = pd_parsers::parse_hand_auto(mtt_src).unwrap();
        free_raw.raw_text.clear();
        free_raw.room_hand_id = "1004".to_string();
        free_raw.format = GameFormat::Flipout;
        free_raw.buyin_cents = 0;
        free_raw.bounty_pool_cents = 0;
        free_raw.buyin_currency = Currency::Usd;
        free_raw.buyin_known = true;
        let ch_free = pd_model::canonicalize_and_verify(free_raw, 1, 4).unwrap();

        let mut unk_raw = pd_parsers::parse_hand_auto(mtt_src).unwrap();
        unk_raw.raw_text.clear();
        unk_raw.room_hand_id = "1005".to_string();
        unk_raw.format = GameFormat::Satellite;
        unk_raw.buyin_cents = 0;
        unk_raw.bounty_pool_cents = 0;
        unk_raw.buyin_currency = Currency::Chips;
        unk_raw.buyin_known = false;
        let ch_unk = pd_model::canonicalize_and_verify(unk_raw, 1, 5).unwrap();

        db.ingest_hands("no_raw_free_unk.txt", vec![ch_free, ch_unk], vec![])
            .unwrap();
        let hh_free = build_export_hh(&db, &db.get_hand_by_uid(4).unwrap().unwrap(), None);
        assert!(!hh_free.contains("$0.90+$0.10"), "freeroll emitted fake $0.90+$0.10: {hh_free}");
        assert!(hh_free.contains("Freeroll USD"), "missing Freeroll label: {hh_free}");
        let parsed_free = pd_parsers::parse_hand_auto(&hh_free).unwrap();
        assert!(parsed_free.buyin_known && parsed_free.buyin_cents == 0);

        let hh_unk = build_export_hh(&db, &db.get_hand_by_uid(5).unwrap().unwrap(), None);
        assert!(!hh_unk.contains("$0.90+$0.10"), "unknown emitted fake $0.90+$0.10: {hh_unk}");
        let parsed_unk = pd_parsers::parse_hand_auto(&hh_unk).unwrap();
        assert!(!parsed_unk.buyin_known && parsed_unk.buyin_cents == 0);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn build_export_hh_voluntary_turn_show_issue3_roundtrips_without_bogus_showdown() {
        let tmp = std::env::temp_dir().join(format!(
            "pd_export_hh_issue3_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let mut db = Database::open_or_create(&tmp).unwrap();

        let wpn_issue3 = "\
Game Hand #2648081297 - Tournament #34339204 - Holdem (No Limit) - Level 11 (2250.00/4500.00) - 2026/01/18 10:11:08 UTC
Table '7' 8-max Seat #8 is the button
Seat 1: Valeron1244 (203036.00)
Seat 2: Guteren (1006082.00)
Seat 4: MillerMaks (167114.00)
Seat 5: tofu123 (187340.00)
Seat 6: ToeTag23 (655397.00)
Seat 8: tuktuk1 (679002.00)
Valeron1244 posts ante 550.00
Guteren posts ante 550.00
MillerMaks posts ante 550.00
tofu123 posts ante 550.00
ToeTag23 posts ante 550.00
tuktuk1 posts ante 550.00
Valeron1244 posts the small blind 2250.00
Guteren posts the big blind 4500.00
*** HOLE CARDS ***
Main pot 3300.00
Dealt to MillerMaks [Td 4s]
MillerMaks folds
tofu123 calls 4500.00
ToeTag23 folds
tuktuk1 folds
Valeron1244 folds
Guteren checks
*** FLOP *** [4d Th 8s]
Main pot 14550.00
Guteren checks
tofu123 checks
*** TURN *** [4d Th 8s] [8h]
Main pot 14550.00
Guteren checks
tofu123 bets 4500.00
Guteren folds
Guteren shows [2h 5c]
Uncalled bet (4500.00) returned to tofu123
tofu123 does not show
*** SUMMARY ***
Total pot 14550.00
Board [4d Th 8s 8h]
Seat 1: Valeron1244 (small blind) folded on the Pre-Flop
Seat 2: Guteren (big blind) showed [2h 5c] and folded on the Turn
Seat 4: MillerMaks folded on the Pre-Flop and did not bet
Seat 5: tofu123 did not show and won 14550.00
Seat 6: ToeTag23 folded on the Pre-Flop and did not bet
Seat 8: tuktuk1 (button) folded on the Pre-Flop";

        let mut raw = pd_parsers::parse_hand_auto(wpn_issue3).unwrap();
        raw.raw_text.clear();
        let mut ch = pd_model::canonicalize_and_verify(raw, 1, 1).unwrap();
        pd_equity::classify::enrich_hand(&mut ch);
        db.ingest_hands("wpn_issue3.txt", vec![ch], vec![]).unwrap();

        let stored = db.get_hand_by_uid(1).unwrap().unwrap();
        let hh = build_export_hh(&db, &stored, None);
        assert!(
            !hh.contains("*** SHOW DOWN ***"),
            "voluntary Turn show must not emit bogus showdown header:\n{hh}"
        );
        let turn_pos = hh.find("*** TURN ***").expect("turn header");
        let show_pos = hh
            .find("Guteren: shows [2h 5c]")
            .expect("Guteren Turn show line");
        let uncalled_pos = hh.find("Uncalled bet").expect("uncalled bet line");
        assert!(
            turn_pos < show_pos && show_pos < uncalled_pos,
            "expected Turn < Guteren shows < Uncalled bet:\n{hh}"
        );
        assert!(
            hh.contains("Guteren (big blind) folded on the Turn"),
            "folded Turn player must say folded on the Turn in summary:\n{hh}"
        );
        assert!(
            !hh.contains("showed [2h 5c] and lost"),
            "folded Turn player must NOT be labeled showed and lost:\n{hh}"
        );

        // Round-trip exported PokerStars HH cleanly through parser & canonicalize
        let rt_raw = pd_parsers::parse_hand_auto(&hh)
            .unwrap_or_else(|e| panic!("round-trip parse failed ({e:?}):\n{hh}"));
        let rt_canon = pd_model::canonicalize_and_verify(rt_raw, 2, 1)
            .unwrap_or_else(|e| panic!("round-trip canonicalize failed ({e:?}):\n{hh}"));
        assert_eq!(rt_canon.accounting.imbalance_units, 0);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn build_cf_dib_v3_header_and_bottom_up_bgra_layout() {
        // 2x2 RGBA: top row Red, Green; bottom row Blue, White
        let rgba = [
            255, 0, 0, 255,   0, 255, 0, 255,
            0, 0, 255, 255,   255, 255, 255, 255,
        ];
        let dib = build_cf_dib_v3(2, 2, &rgba);
        assert_eq!(dib.len(), 40 + 16);
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        assert_eq!(i32::from_le_bytes(dib[4..8].try_into().unwrap()), 2);
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 32);
        // Bottom row emitted first in bottom-up DIB: Blue (BGR=255,0,0), White (255,255,255)
        assert_eq!(&dib[40..48], &[255, 0, 0, 255, 255, 255, 255, 255]);
        // Top row emitted second: Red (BGR=0,0,255), Green (0,255,0)
        assert_eq!(&dib[48..56], &[0, 0, 255, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn v5089_round2_select_deal_seat_never_swaps_to_showdown_villain() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5089_export_nocards_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = pd_storage::Database::open_or_create(&dir).unwrap();
        let hh = "PokerStars Hand #2500099901: Tournament #2200099901, $10+$1 USD Hold'em No Limit - Level I (50/100) - 2025/05/01 12:00:00 UTC\nTable '2200099901 1' 2-max Seat #1 is the button\nSeat 1: VillShow (1000 in chips)\nSeat 2: HeroNoCards (1000 in chips)\nVillShow: posts small blind 50\nHeroNoCards: posts big blind 100\n*** HOLE CARDS ***\nDealt to HeroNoCards [Ah Kd]\nVillShow: calls 50\nHeroNoCards: checks\n*** SHOW DOWN ***\nVillShow: shows [Qh Qc] (a pair of Queens)\nHeroNoCards: mucks hand\nVillShow collected 200 from pot\n*** SUMMARY ***\nTotal pot 200 | Rake 0\nSeat 1: VillShow (button) (small blind) showed [Qh Qc] and won (200)\nSeat 2: HeroNoCards (big blind) mucked [Ah Kd]";
        let (c1, q1) = crate::importer::process_hand_chunk(vec![hh.into()], true, 1);
        let rc = db.ingest_hands("nc.txt", c1, q1).unwrap();
        let mut stored = db.get_hand_by_uid(rc.first_hand_uid.unwrap()).unwrap().unwrap();
        let hero_pid = db
            .resolve_player_id(pd_model::Room::PokerStars, "HeroNoCards")
            .unwrap()
            .unwrap();
        for p in &mut stored.players {
            if p.player_id == hero_pid {
                p.preflop_flags |= pd_model::pf_flags::IS_HERO;
                p.hole_len = 0;
            }
        }
        let mut players_sorted = stored.players.clone();
        players_sorted.sort_by_key(|p| p.seat_no);
        assert!(select_deal_seat_for_export(&players_sorted, Some(2)).is_none());
        assert!(select_deal_seat_for_export(&players_sorted, None).is_none());

        // Anonymous non-hero hand without target_pid preserves fallback onto revealed seat.
        for p in &mut players_sorted {
            p.preflop_flags &= !pd_model::pf_flags::IS_HERO;
        }
        let fallback = select_deal_seat_for_export(&players_sorted, None).expect("anonymous fallback");
        assert_eq!(fallback.seat_no, 1);

        stored.raw_text.clear();
        let exported = build_export_hh_with_options(
            &db,
            &stored,
            None,
            ExportHhOptions {
                force_ps_format: false,
                anonymize: false,
            },
        );
        assert!(
            !exported.contains("Dealt to VillShow ["),
            "must NOT attribute villain cards as Dealt to hero:\n{exported}"
        );
        assert!(
            !exported.contains("Dealt to HeroNoCards ["),
            "hidden hero must not fabricate Dealt to:\n{exported}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws5_batch_hand_summaries_matches_reference_order_duplicates_overlays_and_tombstones() {
        let dir = std::env::temp_dir().join(format!(
            "pd_ws5_batch_summaries_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        let make_hand = |hid: u64, min: u32, hero: &str, v1: &str, v2: &str| {
            format!(
                "PokerStars Hand #{hid}:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:{min:02}:00 UTC\n\
                 Table 'BatchT' 6-max Seat #1 is the button\n\
                 Seat 1: {hero} ($100.00 in chips)\n\
                 Seat 2: {v1} ($100.00 in chips)\n\
                 Seat 3: {v2} ($100.00 in chips)\n\
                 {v1}: posts small blind $0.50\n\
                 {v2}: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to {hero} [Ah Kd]\n\
                 {hero}: raises $2.00 to $3.00\n\
                 {v1}: folds\n\
                 {v2}: calls $2.00\n\
                 *** FLOP *** [As 7d 2c]\n\
                 {v2}: checks\n\
                 {hero}: bets $3.00\n\
                 {v2}: folds\n\
                 Uncalled bet ($3.00) returned to {hero}\n\
                 {hero} collected $6.25 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $6.50 | Rake $0.25\n\
                 Board [As 7d 2c]\n\n"
            )
        };

        // Ingest across 3 separate segments, tombstone segment 2.
        let s1: Vec<String> = (0..8u64)
            .map(|i| make_hand(2000 + i, i as u32, "HeroA", "VillB", "VillC"))
            .collect();
        let (c1, q1) = crate::importer::process_hand_chunk(s1, true, 1);
        db.ingest_hands("seg1.txt", c1, q1).unwrap();

        let s2: Vec<String> = (0..4u64)
            .map(|i| make_hand(3000 + i, (10 + i) as u32, "HeroA", "VillD", "VillE"))
            .collect();
        let (c2, q2) = crate::importer::process_hand_chunk(s2, true, 1);
        let tomb_rep = db.ingest_hands("seg2_tomb.txt", c2, q2).unwrap();

        let s3: Vec<String> = (0..8u64)
            .map(|i| make_hand(4000 + i, (20 + i) as u32, "HeroB", "VillC", "VillF"))
            .collect();
        let (c3, q3) = crate::importer::process_hand_chunk(s3, true, 1);
        db.ingest_hands("seg3.txt", c3, q3).unwrap();

        db.rollback_upload(tomb_rep.upload_id).unwrap();

        let all_uids = vec![
            18, 2, 15, 999_999, 10, 2, 1, 20, 11, 7, 15, 13, 5, 19, 3,
        ];
        let vill_c_id = db
            .resolve_player_id(Room::PokerStars, "VillC")
            .unwrap()
            .expect("VillC id");
        let hero_b_id = db
            .resolve_player_id(Room::PokerStars, "HeroB")
            .unwrap()
            .expect("HeroB id");
        let alias_set: HashSet<u64> = [vill_c_id, hero_b_id].into_iter().collect();

        for (target_pid, alias_opt) in [
            (None, None),
            (Some(vill_c_id), None),
            (None, Some(&alias_set)),
        ] {
            let expected: Vec<HandPreviewItemDto> = all_uids
                .iter()
                .filter_map(|&uid| {
                    let stored = db.get_hand_by_uid(uid).unwrap()?;
                    let resolved =
                        crate::handlers_bulochka::resolve_target_player_for_hand_with_alias_pids(
                            &stored, target_pid, alias_opt,
                        );
                    Some(build_hand_preview_item(&db, &stored, resolved))
                })
                .collect();

            let actual = load_batch_hand_summaries(&db, &all_uids, target_pid, alias_opt).unwrap();
            assert_eq!(
                actual, expected,
                "batch_hand_summaries must be bit-exact with reference get_hand_by_uid"
            );
            // Tombstoned UIDs (10, 11) and missing UID (999_999) must be omitted,
            // while duplicate UIDs (2, 15) must remain in exact input order!
            let actual_uids: Vec<u64> = actual.iter().map(|i| i.hand_uid).collect();
            assert_eq!(actual_uids, vec![18, 2, 15, 2, 1, 20, 7, 15, 13, 5, 19, 3]);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws5_batch_hand_summaries_overlapping_uid_tombstone_does_not_fall_through() {
        let base = std::env::temp_dir().join(format!(
            "pd_ws5_overlap_tomb_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir_a = base.join("db_a");
        let dir_b = base.join("db_b");
        let _ = std::fs::remove_dir_all(&base);

        let make_hand = |hid: u64, min: u32, hero: &str, v1: &str, v2: &str| {
            format!(
                "PokerStars Hand #{hid}:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/02 12:{min:02}:00 UTC\n\
                 Table 'OverlapT' 6-max Seat #1 is the button\n\
                 Seat 1: {hero} ($100.00 in chips)\n\
                 Seat 2: {v1} ($100.00 in chips)\n\
                 Seat 3: {v2} ($100.00 in chips)\n\
                 {v1}: posts small blind $0.50\n\
                 {v2}: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to {hero} [Ah Kd]\n\
                 {hero}: raises $2.00 to $3.00\n\
                 {v1}: folds\n\
                 {v2}: folds\n\
                 Uncalled bet ($2.00) returned to {hero}\n\
                 {hero} collected $2.50 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $2.50 | Rake $0.00\n\n"
            )
        };

        // DB A: seg 1 (upload 1, live) has UIDs 1..=4; seg 2 (upload 2, tombstoned) has UIDs 5..=6.
        let seg2_a_dir;
        {
            let mut db_a = Database::open_or_create(&dir_a).unwrap();
            let s1: Vec<String> = (0..4u64)
                .map(|i| make_hand(10_000 + i, i as u32, "HeroA", "VillB", "VillC"))
                .collect();
            let (c1, q1) = crate::importer::process_hand_chunk(s1, true, 1);
            db_a.ingest_hands("a_seg1.txt", c1, q1).unwrap();

            let s2: Vec<String> = (0..2u64)
                .map(|i| make_hand(20_000 + i, (10 + i) as u32, "HeroA", "VillB", "VillC"))
                .collect();
            let (c2, q2) = crate::importer::process_hand_chunk(s2, true, 1);
            let rep2 = db_a.ingest_hands("a_seg2.txt", c2, q2).unwrap();
            db_a.rollback_upload(rep2.upload_id).unwrap();
            seg2_a_dir = db_a.segments()[1].dir().to_path_buf();
        }

        // DB B: seg 1 (upload 1) has UID 1; seg 2 (upload 2) has UIDs 2..=5 (overlaps DB A's seg 1!).
        let seg2_b_dir;
        {
            let mut db_b = Database::open_or_create(&dir_b).unwrap();
            let s1 = vec![make_hand(30_000, 0, "HeroA", "VillB", "VillC")];
            let (c1, q1) = crate::importer::process_hand_chunk(s1, true, 1);
            db_b.ingest_hands("b_seg1.txt", c1, q1).unwrap();

            let s2: Vec<String> = (0..4u64)
                .map(|i| make_hand(40_000 + i, (20 + i) as u32, "HeroA", "VillB", "VillC"))
                .collect();
            let (c2, q2) = crate::importer::process_hand_chunk(s2, true, 1);
            db_b.ingest_hands("b_seg2.txt", c2, q2).unwrap();
            seg2_b_dir = db_b.segments()[1].dir().to_path_buf();
        }

        // Swap DB A's tombstoned seg_000002 with DB B's overlapping seg_000002 (same seg_id=2, upload_id=2,
        // UIDs 2..=5 overlapping live seg_000001 UIDs 1..=4).
        std::fs::remove_dir_all(&seg2_a_dir).unwrap();
        std::fs::create_dir_all(&seg2_a_dir).unwrap();
        for entry in std::fs::read_dir(&seg2_b_dir).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), seg2_a_dir.join(entry.file_name())).unwrap();
        }

        let db = Database::open_or_create(&dir_a).unwrap();
        let req_uids = vec![1, 2, 3, 4, 5];

        // Reference: `get_hand_by_uid` finds UIDs 2..=4 in newer tombstoned seg 2 -> None!
        assert!(db.get_hand_by_uid(1).unwrap().is_some());
        for uid in [2u64, 3, 4, 5] {
            assert!(
                db.get_hand_by_uid(uid).unwrap().is_none(),
                "reference get_hand_by_uid({uid}) must return None when newer overlapping segment is tombstoned"
            );
        }

        let expected: Vec<HandPreviewItemDto> = req_uids
            .iter()
            .filter_map(|&uid| {
                let stored = db.get_hand_by_uid(uid).unwrap()?;
                Some(build_hand_preview_item(&db, &stored, None))
            })
            .collect();
        let actual = load_batch_hand_summaries(&db, &req_uids, None, None).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            actual.iter().map(|i| i.hand_uid).collect::<Vec<_>>(),
            vec![1],
            "tombstoned overlapping UIDs 2..=4 must NOT fall through to older live segment"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ws5_batch_hand_summaries_pot_meta_fast_path_is_bit_exact_and_falls_back_on_corruption() {
        let dir = std::env::temp_dir().join(format!(
            "pd_ws5_pot_meta_batch_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        // Mix of hand shapes: uncalled bet, multi-street showdown with rake, walk, and MTT antes + all-in.
        let hands = vec![
            // 1. Walk (SB folds, BB wins uncalled)
            "PokerStars Hand #51001:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/03 10:00:00 UTC\n\
             Table 'PotMeta1' 6-max Seat #1 is the button\n\
             Seat 1: HeroA ($100.00 in chips)\n\
             Seat 2: VillB ($100.00 in chips)\n\
             HeroA: posts small blind $0.50\n\
             VillB: posts big blind $1.00\n\
             *** HOLE CARDS ***\n\
             Dealt to HeroA [7c 2d]\n\
             HeroA: folds\n\
             Uncalled bet ($0.50) returned to VillB\n\
             VillB collected $1.00 from pot\n\
             *** SUMMARY ***\n\
             Total pot $1.00 | Rake $0.00\n\n"
                .to_string(),
            // 2. Multi-street showdown with rake
            "PokerStars Hand #51002:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/03 10:01:00 UTC\n\
             Table 'PotMeta1' 6-max Seat #1 is the button\n\
             Seat 1: HeroA ($100.00 in chips)\n\
             Seat 2: VillB ($100.00 in chips)\n\
             Seat 3: VillC ($100.00 in chips)\n\
             VillB: posts small blind $0.50\n\
             VillC: posts big blind $1.00\n\
             *** HOLE CARDS ***\n\
             Dealt to HeroA [As Ks]\n\
             HeroA: raises $2.00 to $3.00\n\
             VillB: calls $2.50\n\
             VillC: folds\n\
             *** FLOP *** [Ah 9d 2c]\n\
             VillB: checks\n\
             HeroA: bets $4.00\n\
             VillB: calls $4.00\n\
             *** TURN *** [Ah 9d 2c] [Kd]\n\
             VillB: checks\n\
             HeroA: bets $10.00\n\
             VillB: calls $10.00\n\
             *** RIVER *** [Ah 9d 2c Kd] [3s]\n\
             VillB: checks\n\
             HeroA: checks\n\
             *** SHOW DOWN ***\n\
             HeroA: shows [As Ks] (two pair, Aces and Kings)\n\
             VillB: mucks hand\n\
             HeroA collected $33.50 from pot\n\
             *** SUMMARY ***\n\
             Total pot $35.00 | Rake $1.50\n\
             Board [Ah 9d 2c Kd 3s]\n\n"
                .to_string(),
            // 3. MTT with antes + uncalled all-in
            "PokerStars Hand #51003: Tournament #999001, $10+$1 USD Hold'em No Limit - Level III (25/50) - 2026/05/03 10:02:00 UTC\n\
             Table '999001 1' 6-max Seat #1 is the button\n\
             Seat 1: HeroA (1500 in chips)\n\
             Seat 2: VillB (900 in chips)\n\
             Seat 3: VillC (1200 in chips)\n\
             HeroA: posts the ante 10\n\
             VillB: posts the ante 10\n\
             VillC: posts the ante 10\n\
             VillB: posts small blind 25\n\
             VillC: posts big blind 50\n\
             *** HOLE CARDS ***\n\
             Dealt to HeroA [Qh Qd]\n\
             HeroA: raises 1440 to 1490 and is all-in\n\
             VillB: calls 865 and is all-in\n\
             VillC: folds\n\
             Uncalled bet (600) returned to HeroA\n\
             *** FLOP *** [Qc 4h 2s]\n\
             *** TURN *** [Qc 4h 2s] [9s]\n\
             *** RIVER *** [Qc 4h 2s 9s] [Jd]\n\
             *** SHOW DOWN ***\n\
             HeroA: shows [Qh Qd] (three of a kind, Queens)\n\
             VillB: shows [Ad Kh] (high card Ace)\n\
             HeroA collected 1860 from pot\n\
             *** SUMMARY ***\n\
             Total pot 1860 | Rake 0\n\
             Board [Qc 4h 2s 9s Jd]\n\n"
                .to_string(),
        ];
        let (chunk, quality) = crate::importer::process_hand_chunk(hands, true, 1);
        db.ingest_hands("pot_meta_test.txt", chunk, quality).unwrap();

        let seg = &db.segments()[0];
        let pot_meta_path = seg.sidecar_path("pot_meta.bin");
        assert!(!pot_meta_path.exists(), "pot_meta.bin should not exist yet");

        let uids = vec![1, 2, 3, 2];
        let without_sidecar = load_batch_hand_summaries(&db, &uids, None, None).unwrap();

        // Trigger pot_meta.bin creation via `compute_pot_report`.
        pd_stats::compute_pot_report(
            &db,
            &pd_stats::Subject::AllPlayers,
            "Pool",
            &pd_stats::PotReportSpec::default(),
        )
        .unwrap();
        assert!(
            pot_meta_path.is_file(),
            "compute_pot_report must materialize pot_meta.bin"
        );

        let with_sidecar = load_batch_hand_summaries(&db, &uids, None, None).unwrap();
        assert_eq!(
            with_sidecar, without_sidecar,
            "pot_meta.bin fast-path must be 100% bit-exact with EventSuperchunkCursor"
        );
        assert!(with_sidecar.iter().all(|h| h.pot_bb > 0.0));

        // Corrupt/truncate pot_meta.bin -> must cleanly fall back to events.zst with identical output!
        std::fs::write(&pot_meta_path, b"PDPOTM01truncated").unwrap();
        let after_corrupt = load_batch_hand_summaries(&db, &uids, None, None).unwrap();
        assert_eq!(after_corrupt, without_sidecar);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
