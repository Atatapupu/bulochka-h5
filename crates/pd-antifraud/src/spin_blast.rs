//! Spin & Go / 888 BLAST profiling and game-chain reconstruction (`cEV/game`).
//!
//! Computes:
//! - 1-bb effective stack action buckets (`min_stack_bb..=max_stack_bb`, default `1..=25`) across
//!   3-max (`BTN`, `SB`, `BB`) and HU (`SB`, `BB`) spots for `[Fold, Limp, MinRaise, Jam]`;
//! - Per-`(spot_group, eff_stack_bb, combo_169)` Shannon entropy (bits, base 2);
//! - Game chain reconstruction (`cEV/game` and `net_chips/game`) via chronological
//!   `(timestamp_utc, room_hand_id_u64, hand_uid)` + `tournament_hash` + exact stack continuity,
//!   falling back seamlessly to `"stack_graph"` when `#Game No` (`room_hand_id_u64`) is `0`.
//!
//! Strictly NO medians anywhere (`HonestSummary`: `n`, `sum`, `mean`, `min`, `max`, `std_dev`).

use crate::behavioral::{AntifraudSidecarView, DBOOL_STRICT_ALLIN};
use crate::error::{AntiFraudError, Result};
use crate::similarity::{for_each_hand_events_in_chunk, split_sorted_into_block_chunks};
use crate::stats_math::{antifraud_pool, HonestSummary};
use pd_model::{
    ev_flags, pf_flags, ActionKind, Card, Currency, EventV2Rec, GameFormat, HandRec,
    PlayerHandRec, Position, Room, Street, UNIT_SCALE,
};
use pd_stats::decisions_sidecar::{SEAT_FLAG_HERO_HAD_ALLIN, SEAT_FLAG_NEEDS_FULL_REPLAY};
use pd_stats::{QueryFilter, Subject};
use pd_storage::{Database, EventSuperchunkScratch, SegmentReader, TournamentSummaryRecord};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

const RANKS_DESC: [char; 13] = [
    'A', 'K', 'Q', 'J', 'T', '9', '8', '7', '6', '5', '4', '3', '2',
];

/// Canonical 13x13 label (`AA`, `AKs`, `AKo`, ...) matching `Card::matrix_169_index`.
pub fn matrix_169_label(idx: u8) -> String {
    let i = idx as usize;
    if i >= 169 {
        return "??".to_string();
    }
    let row = i / 13;
    let col = i % 13;
    if row == col {
        format!("{}{}", RANKS_DESC[row], RANKS_DESC[col])
    } else if col > row {
        format!("{}{}s", RANKS_DESC[row], RANKS_DESC[col])
    } else {
        format!("{}{}o", RANKS_DESC[col], RANKS_DESC[row])
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SpinBlastConfig {
    /// Lowest whole-bb effective stack bin to bucket (default `1`).
    pub min_stack_bb: u32,
    /// Highest whole-bb effective stack bin to bucket (default `25`).
    pub max_stack_bb: u32,
    /// Minimum opportunities per `(spot, eff_stack_bb, combo_169)` for entropy reporting (default `5`).
    pub min_cell_n: u64,
    /// Maximum timestamp gap (seconds) between consecutive hands of the same Spin/BLAST game (default `600`).
    pub max_game_gap_secs: i64,
    /// Maximum reconstructed game chains to inline in `games` (summaries always cover ALL games; default `500`).
    pub max_games_listed: usize,
    /// When `true`, restrict Strictly to `GameFormat::BlastSpin`; default `false` includes any 2-max/3-max hand passing `query`.
    pub only_blast_spin_format: bool,
    #[serde(default)]
    pub query: QueryFilter,
}

impl Default for SpinBlastConfig {
    fn default() -> Self {
        Self {
            min_stack_bb: 1,
            max_stack_bb: 25,
            min_cell_n: 5,
            max_game_gap_secs: 600,
            max_games_listed: 500,
            only_blast_spin_format: false,
            query: QueryFilter::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpinBlastSpotBucket {
    pub table_state: String,
    pub position: String,
    pub spot_key: String,
    pub eff_stack_bb: u32,
    pub opps: u64,
    pub fold: u64,
    pub limp: u64,
    pub min_raise: u64,
    pub jam: u64,
    pub shannon_entropy_bits: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpinBlastComboEntropy {
    pub spot_group: String,
    pub eff_stack_bb: u32,
    pub combo_idx: u8,
    pub combo_label: String,
    pub opps: u64,
    pub counts: [u64; 4],
    pub shannon_entropy_bits: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpinBlastGameChain {
    pub game_index: usize,
    pub method: String,
    pub tournament_hash: u64,
    pub hands: u64,
    pub first_timestamp_utc: i64,
    pub last_timestamp_utc: i64,
    pub first_room_hand_id: u64,
    pub last_room_hand_id: u64,
    pub net_chips: f64,
    pub ev_chips: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpinBlastProfileReport {
    pub player_id: u64,
    pub player_name: String,
    pub room: String,
    pub total_hands: u64,
    pub qualified_spots: u64,
    pub games_reconstructed: usize,
    pub reconstruction_method: String,
    pub cev_per_game: Option<f64>,
    pub net_chips_per_game_mean: Option<f64>,
    pub net_chips_per_game: HonestSummary,
    pub ev_chips_per_game: HonestSummary,
    pub entropy_summary: HonestSummary,
    pub spot_buckets: Vec<SpinBlastSpotBucket>,
    pub combo_entropies: Vec<SpinBlastComboEntropy>,
    pub action_cells: BTreeMap<String, Vec<u64>>,
    pub games: Vec<SpinBlastGameChain>,
}

#[derive(Clone, Debug)]
struct HandChainSample {
    timestamp_utc: i64,
    hand_uid: u64,
    room_hand_id_num: u64,
    tournament_hash: u64,
    n_players: u8,
    starting_stack: i64,
    net_units: i64,
    ev_net_units: i64,
}

#[derive(Default)]
struct SpinBlastSegAcc {
    spot_counts: HashMap<(&'static str, &'static str, &'static str, u32), [u64; 4]>,
    combo_counts: HashMap<(&'static str, u32, u8), [u64; 4]>,
}

#[inline]
fn shannon_entropy_4(counts: &[u64; 4]) -> f64 {
    let tot: u64 = counts.iter().sum();
    if tot == 0 {
        return 0.0;
    }
    let tot_f = tot as f64;
    let mut h = 0.0f64;
    for &c in counts {
        if c > 0 {
            let p = (c as f64) / tot_f;
            h -= p * p.log2();
        }
    }
    h.max(0.0)
}

#[inline]
fn classify_spot(n_players: u8, pos: Position) -> Option<(&'static str, &'static str, &'static str)> {
    match n_players {
        2 => match pos {
            Position::Btn | Position::Sb => Some(("hu", "SB", "hu_SB")),
            Position::Bb => Some(("hu", "BB", "hu_BB")),
            _ => None,
        },
        3 => match pos {
            Position::Co => Some(("3max", "CO", "3max_CO")),
            Position::Btn => Some(("3max", "BTN", "3max_BTN")),
            Position::Sb => Some(("3max", "SB", "3max_SB")),
            Position::Bb => Some(("3max", "BB", "3max_BB")),
            _ => None,
        },
        4 => match pos {
            Position::Hj => Some(("4max", "HJ", "4max_HJ")),
            Position::Co | Position::Utg => Some(("4max", "CO", "4max_CO")),
            Position::Btn => Some(("4max", "BTN", "4max_BTN")),
            Position::Sb => Some(("4max", "SB", "4max_SB")),
            Position::Bb => Some(("4max", "BB", "4max_BB")),
            _ => None,
        },
        5 | 6 => match pos {
            Position::Utg2 => Some(("5-6max", "MP", "5-6max_MP")),
            Position::Lj => Some(("5-6max", "LJ", "5-6max_LJ")),
            Position::Hj => Some(("5-6max", "HJ", "5-6max_HJ")),
            Position::Co => Some(("5-6max", "CO", "5-6max_CO")),
            Position::Btn => Some(("5-6max", "BTN", "5-6max_BTN")),
            Position::Sb => Some(("5-6max", "SB", "5-6max_SB")),
            Position::Bb => Some(("5-6max", "BB", "5-6max_BB")),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum SidecarPreflopResult {
    Bucket(u32, usize),
    NoMatch,
    NeedFallback,
}

/// Zero-Zstd sidecar resolution of [`first_preflop_decision_bucket`]:
/// - Full (`decisions_hot` + `decisions_lines` + `decisions_num`): 100% bit-exact bucket in O(1) mmap.
/// - Lean (`decisions_hot` + `decisions_lines`): skips 0-preflop-decision seats AND provably skips
///   any deep hand whose `eff_stack_at_decision` is mathematically guaranteed `> hi_bb`
///   (e.g. 99%+ of 100bb Cash hands when `max_stack_bb == 25`).
#[inline]
fn eval_first_preflop_decision_from_sidecar(
    sidecar: &AntifraudSidecarView,
    hand: &HandRec,
    h_idx: usize,
    seat_idx: u8,
    bb: i64,
    hi_bb_opt: Option<u32>,
) -> SidecarPreflopResult {
    let Some(s_pos) = sidecar.find_seat(h_idx, seat_idx) else {
        return SidecarPreflopResult::NeedFallback;
    };
    let seats = sidecar.seats_hot();
    let seat = seats[s_pos];
    if (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) != 0 {
        return SidecarPreflopResult::NeedFallback;
    }
    if seat.dec_count == 0 {
        return SidecarPreflopResult::NoMatch;
    }
    let d0 = seat.dec_start as usize;
    let Some(&d_hot) = sidecar.decs_hot().get(d0) else {
        return SidecarPreflopResult::NeedFallback;
    };
    if d_hot.street_u8() != 0 {
        return SidecarPreflopResult::NoMatch;
    }
    let Some(decs_lines) = sidecar.decs_lines() else {
        return SidecarPreflopResult::NeedFallback;
    };
    let Some(&d_line) = decs_lines.get(d0) else {
        return SidecarPreflopResult::NeedFallback;
    };

    // Full mode (`decisions_num.bin` present): 100% bit-exact bucket from mmap!
    if let Some(d_num) = sidecar.decs_num().and_then(|dn| dn.get(d0)) {
        let eff_units = if d_num.eff_stack_at_decision > 0 {
            d_num.eff_stack_at_decision
        } else {
            d_num.own_stack_before
        };
        if eff_units <= 0 || bb <= 0 {
            return SidecarPreflopResult::NoMatch;
        }
        let bb_round = ((eff_units as i128 * 2 + bb as i128) / (2 * bb as i128)) as i64;
        if bb_round <= 0 {
            return SidecarPreflopResult::NoMatch;
        }
        let act = d_hot.action();
        let is_jam = act == ActionKind::AllIn
            || (d_line.bool_flags & DBOOL_STRICT_ALLIN) != 0
            || (d_num.amount > 0 && d_num.amount >= eff_units);
        let bucket = if act == ActionKind::Fold {
            0
        } else if is_jam {
            3
        } else if matches!(act, ActionKind::Bet | ActionKind::Raise) {
            2
        } else if act == ActionKind::Call || act == ActionKind::Check {
            1
        } else {
            return SidecarPreflopResult::NoMatch;
        };
        return SidecarPreflopResult::Bucket(bb_round as u32, bucket);
    }

    // Lean mode exact upper-bound `hi_bb` skip:
    // By preflop chip conservation, for any non-folded, non-sitting-out, non-allin opponent `j`,
    // `rem_j + invested_street[j] - invested_street[hero] >= starting_stack[j] - ante[j] - max_post`.
    // Thus if `hero.starting_stack >= threshold` AND at least one live non-folded opponent has
    // `starting_stack >= threshold` where `threshold = (hi_bb + 1) * bb + max_post`, then
    // `eff_stack_at_decision >= (hi_bb + 1) * bb` => `bb_round >= hi_bb + 1 > hi_bb` is 100% guaranteed!
    if let Some(hi_bb) = hi_bb_opt {
        if bb > 0
            && (hand.flags & (pd_model::hand_flags::HAS_BOMB_POT | pd_model::hand_flags::HAS_STRADDLE)) == 0
        {
            let max_post = bb
                .saturating_mul(3)
                .saturating_add(hand.sb_units.max(0))
                .saturating_add(hand.ante_units.max(0))
                .saturating_add(hand.straddle_units.max(0));
            let threshold = ((hi_bb as i64).saturating_add(1))
                .saturating_mul(bb)
                .saturating_add(max_post);
            let fins = sidecar.seats_fin();
            if fins[s_pos].starting_stack >= threshold {
                if let (Some(h_metas), Some(tokens)) =
                    (sidecar.hands_line_meta(), sidecar.line_tokens())
                {
                    if let Some(h_meta) = h_metas.get(h_idx) {
                        if h_meta.st_tok_lens[0] < u8::MAX {
                            let tok_start = h_meta.tok_start as usize;
                            let tok_len = (d_line.street_tok_end as usize)
                                .min(h_meta.st_tok_lens[0] as usize);
                            let tok_end = tok_start.saturating_add(tok_len);
                            if tok_end <= tokens.len() {
                                let mut folded_mask = 0u16;
                                for tok in &tokens[tok_start..tok_end] {
                                    if tok.action == ActionKind::Fold as u8 && tok.actor_seat < 16 {
                                        folded_mask |= 1u16 << tok.actor_seat;
                                    }
                                }
                                let offsets = sidecar.hand_seat_offsets();
                                let hs_start = offsets[h_idx] as usize;
                                let hs_end = offsets[h_idx + 1] as usize;
                                for o_pos in hs_start..hs_end {
                                    if o_pos == s_pos {
                                        continue;
                                    }
                                    let other = seats[o_pos];
                                    if other.seat_idx >= 16
                                        || other.position == 0
                                        || (other.sidecar_flags & SEAT_FLAG_HERO_HAD_ALLIN) != 0
                                        || (folded_mask & (1u16 << other.seat_idx)) != 0
                                    {
                                        continue;
                                    }
                                    // Confirmed non-sitting-out participant (`dec_count > 0` or preflop/flop flag).
                                    let other_live = other.dec_count > 0
                                        || (other.preflop_flags
                                            & (pf_flags::VPIP
                                                | pf_flags::SAW_FLOP
                                                | pf_flags::BB_WALK))
                                            != 0;
                                    if other_live && fins[o_pos].starting_stack >= threshold {
                                        return SidecarPreflopResult::NoMatch;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    SidecarPreflopResult::NeedFallback
}

#[inline]
fn first_preflop_decision_bucket(
    events: &[EventV2Rec],
    hero_seat: u8,
    bb: i64,
) -> Option<(u32, usize)> {
    for ev in events {
        let st = Street::from_u8(ev.street);
        if st != Street::Preflop {
            if st.is_betting_street() {
                break;
            }
            continue;
        }
        if ev.actor_seat != hero_seat {
            continue;
        }
        let act = ActionKind::from_u8(ev.action);
        if !act.is_decision() {
            continue;
        }
        let eff_units = if ev.eff_stack_at_decision > 0 {
            ev.eff_stack_at_decision
        } else {
            ev.own_stack_before
        };
        if eff_units <= 0 || bb <= 0 {
            return None;
        }
        let bb_round = ((eff_units as i128 * 2 + bb as i128) / (2 * bb as i128)) as i64;
        if bb_round <= 0 {
            return None;
        }
        let is_jam = act == ActionKind::AllIn
            || (ev.flags & ev_flags::STRICT_ALLIN) != 0
            || (ev.amount > 0 && ev.amount >= eff_units);
        let bucket = if act == ActionKind::Fold {
            0
        } else if is_jam {
            3
        } else if matches!(act, ActionKind::Bet | ActionKind::Raise) {
            2
        } else if act == ActionKind::Call || act == ActionKind::Check {
            1
        } else {
            return None;
        };
        return Some((bb_round as u32, bucket));
    }
    None
}

struct OpenGameChain {
    t_hash: u64,
    hands: u64,
    first_ts: i64,
    last_ts: i64,
    first_hid: u64,
    last_hid: u64,
    has_room_id: bool,
    has_nonconst_thash: bool,
    last_n_players: u8,
    expected_next_stack: i64,
    net_units_sum: i128,
    ev_units_sum: i128,
}

impl OpenGameChain {
    fn into_report(self, game_index: usize) -> SpinBlastGameChain {
        let method = if self.has_room_id {
            "room_hand_id"
        } else if self.has_nonconst_thash {
            "tournament_hash"
        } else {
            "stack_graph"
        };
        let scale = UNIT_SCALE as f64;
        SpinBlastGameChain {
            game_index,
            method: method.to_string(),
            tournament_hash: self.t_hash,
            hands: self.hands,
            first_timestamp_utc: self.first_ts,
            last_timestamp_utc: self.last_ts,
            first_room_hand_id: self.first_hid,
            last_room_hand_id: self.last_hid,
            net_chips: (self.net_units_sum as f64) / scale,
            ev_chips: (self.ev_units_sum as f64) / scale,
        }
    }
}

fn reconstruct_spin_games(
    mut samples: Vec<HandChainSample>,
    max_game_gap_secs: i64,
) -> (Vec<SpinBlastGameChain>, String) {
    if samples.is_empty() {
        return (Vec::new(), "none".to_string());
    }
    if samples.len() >= 16_384 {
        antifraud_pool().install(|| {
            samples.par_sort_unstable_by_key(|s| (s.timestamp_utc, s.room_hand_id_num, s.hand_uid));
        });
    } else {
        samples.sort_unstable_by_key(|s| (s.timestamp_utc, s.room_hand_id_num, s.hand_uid));
    }

    let mut first_thash = 0u64;
    let mut thash_is_informative = false;
    for s in &samples {
        if s.tournament_hash != 0 {
            if first_thash == 0 {
                first_thash = s.tournament_hash;
            } else if s.tournament_hash != first_thash {
                thash_is_informative = true;
                break;
            }
        }
    }

    let mut open: Vec<OpenGameChain> = Vec::new();
    let mut finished: Vec<OpenGameChain> = Vec::new();
    // Index `t_hash -> indices in open` when `thash_is_informative` so multi-tabling stays O(1).
    let mut by_thash: HashMap<u64, Vec<usize>> = HashMap::new();
    // Index `expected_next_stack -> indices in open` for O(1) lookup whenever `s.tournament_hash == 0`
    // (where `same_game == false`, so only `expected_next_stack in {stack-1, stack, stack+1}` can match!).
    let mut by_stack: HashMap<i64, Vec<usize>> = HashMap::new();
    let mut min_open_ts: i64 = i64::MAX;
    let mut has_zero_stack = false;

    let remove_from_idx_u64 = |map: &mut HashMap<u64, Vec<usize>>, key: u64, idx: usize| {
        if let Some(v) = map.get_mut(&key) {
            if let Some(p) = v.iter().position(|&x| x == idx) {
                v.swap_remove(p);
            }
            if v.is_empty() {
                map.remove(&key);
            }
        }
    };
    let replace_in_idx_u64 =
        |map: &mut HashMap<u64, Vec<usize>>, key: u64, old_idx: usize, new_idx: usize| {
            if let Some(v) = map.get_mut(&key) {
                if let Some(slot) = v.iter_mut().find(|x| **x == old_idx) {
                    *slot = new_idx;
                }
            }
        };
    let remove_from_idx_i64 = |map: &mut HashMap<i64, Vec<usize>>, key: i64, idx: usize| {
        if let Some(v) = map.get_mut(&key) {
            if let Some(p) = v.iter().position(|&x| x == idx) {
                v.swap_remove(p);
            }
            if v.is_empty() {
                map.remove(&key);
            }
        }
    };
    let replace_in_idx_i64 =
        |map: &mut HashMap<i64, Vec<usize>>, key: i64, old_idx: usize, new_idx: usize| {
            if let Some(v) = map.get_mut(&key) {
                if let Some(slot) = v.iter_mut().find(|x| **x == old_idx) {
                    *slot = new_idx;
                }
            }
        };

    for s in samples {
        // Fast-path skip `close_stale` when provably no open chain is stale or busted.
        let need_close = has_zero_stack
            || (s.timestamp_utc != 0
                && min_open_ts != i64::MAX
                && s.timestamp_utc.saturating_sub(min_open_ts) > max_game_gap_secs);
        if need_close {
            let mut i = 0usize;
            let mut new_min_ts = i64::MAX;
            let mut new_has_zero = false;
            while i < open.len() {
                let gap_ok = s.timestamp_utc == 0
                    || open[i].last_ts == 0
                    || s.timestamp_utc.saturating_sub(open[i].last_ts) <= max_game_gap_secs;
                if !gap_ok || open[i].expected_next_stack <= 0 {
                    let last_idx = open.len() - 1;
                    let done = open.swap_remove(i);
                    if thash_is_informative {
                        remove_from_idx_u64(&mut by_thash, done.t_hash, i);
                        if i < open.len() {
                            replace_in_idx_u64(&mut by_thash, open[i].t_hash, last_idx, i);
                        }
                    }
                    if done.expected_next_stack > 0 {
                        remove_from_idx_i64(&mut by_stack, done.expected_next_stack, i);
                    }
                    if i < open.len() && open[i].expected_next_stack > 0 {
                        replace_in_idx_i64(&mut by_stack, open[i].expected_next_stack, last_idx, i);
                    }
                    finished.push(done);
                } else {
                    if open[i].last_ts != 0 && open[i].last_ts < new_min_ts {
                        new_min_ts = open[i].last_ts;
                    }
                    if open[i].expected_next_stack <= 0 {
                        new_has_zero = true;
                    }
                    i += 1;
                }
            }
            min_open_ts = new_min_ts;
            has_zero_stack = new_has_zero;
        }

        let mut best_idx: Option<usize> = None;
        let mut best_score: (i64, i64) = (i64::MAX, i64::MIN);
        let mut eval_candidate = |idx: usize, ch: &OpenGameChain| {
            if thash_is_informative
                && s.tournament_hash != 0
                && ch.t_hash != 0
                && s.tournament_hash != ch.t_hash
            {
                return;
            }
            if s.n_players > ch.last_n_players {
                return;
            }
            if s.starting_stack <= 0 || ch.expected_next_stack <= 0 {
                return;
            }
            let same_game = s.tournament_hash != 0 && s.tournament_hash == ch.t_hash;
            let diff = (s.starting_stack - ch.expected_next_stack).abs();
            // A lost hand breaks the stack chain, but identical non-zero tournament hash is one game.
            if diff > 1 && !same_game {
                return;
            }
            let hid_ok = s.room_hand_id_num == 0
                || ch.last_hid == 0
                || s.room_hand_id_num > ch.last_hid;
            if !hid_ok {
                return;
            }
            let same_th = if same_game { 0 } else { 1 };
            let key = (diff.min(1) + same_th * 10, ch.last_ts);
            let better = match best_idx {
                None => true,
                Some(b_idx) => {
                    key.0 < best_score.0
                        || (key.0 == best_score.0
                            && (key.1 > best_score.1 || (key.1 == best_score.1 && idx < b_idx)))
                }
            };
            if better {
                best_idx = Some(idx);
                best_score = key;
            }
        };

        if s.starting_stack > 0 {
            if thash_is_informative && s.tournament_hash != 0 {
                if let Some(cands) = by_thash.get(&s.tournament_hash) {
                    for &idx in cands {
                        eval_candidate(idx, &open[idx]);
                    }
                }
                if let Some(cands) = by_thash.get(&0) {
                    for &idx in cands {
                        eval_candidate(idx, &open[idx]);
                    }
                }
            } else if s.tournament_hash == 0 {
                for probe in [
                    s.starting_stack.saturating_sub(1),
                    s.starting_stack,
                    s.starting_stack.saturating_add(1),
                ] {
                    if probe > 0 {
                        if let Some(cands) = by_stack.get(&probe) {
                            for &idx in cands {
                                eval_candidate(idx, &open[idx]);
                            }
                        }
                    }
                }
            } else {
                for (idx, ch) in open.iter().enumerate() {
                    eval_candidate(idx, ch);
                }
            }
        }

        if let Some(idx) = best_idx {
            let ch = &mut open[idx];
            let old_th = ch.t_hash;
            let old_exp = ch.expected_next_stack;
            ch.hands += 1;
            ch.last_ts = s.timestamp_utc;
            if s.timestamp_utc != 0 && s.timestamp_utc < min_open_ts {
                min_open_ts = s.timestamp_utc;
            }
            if ch.first_hid == 0 && s.room_hand_id_num > 0 {
                ch.first_hid = s.room_hand_id_num;
            }
            if s.room_hand_id_num > 0 {
                ch.last_hid = s.room_hand_id_num;
                ch.has_room_id = true;
            }
            if ch.t_hash == 0 && s.tournament_hash != 0 {
                ch.t_hash = s.tournament_hash;
                if thash_is_informative {
                    remove_from_idx_u64(&mut by_thash, old_th, idx);
                    by_thash.entry(ch.t_hash).or_default().push(idx);
                }
            }
            ch.has_nonconst_thash |= thash_is_informative && s.tournament_hash != 0;
            ch.last_n_players = s.n_players;
            let new_exp = s.starting_stack.saturating_add(s.net_units);
            ch.expected_next_stack = new_exp;
            if new_exp != old_exp {
                if old_exp > 0 {
                    remove_from_idx_i64(&mut by_stack, old_exp, idx);
                }
                if new_exp > 0 {
                    by_stack.entry(new_exp).or_default().push(idx);
                }
            }
            if new_exp <= 0 {
                has_zero_stack = true;
            }
            ch.net_units_sum += s.net_units as i128;
            ch.ev_units_sum += s.ev_net_units as i128;
        } else {
            let exp_next = s.starting_stack.saturating_add(s.net_units);
            if exp_next <= 0 {
                has_zero_stack = true;
            }
            if s.timestamp_utc != 0 && s.timestamp_utc < min_open_ts {
                min_open_ts = s.timestamp_utc;
            }
            let new_idx = open.len();
            open.push(OpenGameChain {
                t_hash: s.tournament_hash,
                hands: 1,
                first_ts: s.timestamp_utc,
                last_ts: s.timestamp_utc,
                first_hid: s.room_hand_id_num,
                last_hid: s.room_hand_id_num,
                has_room_id: s.room_hand_id_num > 0,
                has_nonconst_thash: thash_is_informative && s.tournament_hash != 0,
                last_n_players: s.n_players,
                expected_next_stack: exp_next,
                net_units_sum: s.net_units as i128,
                ev_units_sum: s.ev_net_units as i128,
            });
            if thash_is_informative {
                by_thash.entry(s.tournament_hash).or_default().push(new_idx);
            }
            if exp_next > 0 {
                by_stack.entry(exp_next).or_default().push(new_idx);
            }
        }
    }

    finished.extend(open);
    finished.sort_by_key(|c| (c.first_ts, c.first_hid, c.t_hash));

    let mut methods_seen: HashSet<String> = HashSet::new();
    let chains: Vec<SpinBlastGameChain> = finished
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let rep = c.into_report(i + 1);
            methods_seen.insert(rep.method.clone());
            rep
        })
        .collect();

    let method = if chains.is_empty() {
        "none".to_string()
    } else if methods_seen.len() == 1 {
        methods_seen.into_iter().next().unwrap()
    } else {
        "mixed".to_string()
    };
    (chains, method)
}

/// Build a Spin/BLAST 1-bb profile, Shannon entropy, and reconstructed `cEV/game` report for `player_id`.
pub fn build_spin_blast_profile(
    db: &Database,
    player_id: u64,
    cfg: &SpinBlastConfig,
) -> Result<SpinBlastProfileReport> {
    build_spin_blast_profile_cancellable(db, player_id, cfg, &|| false)
}

/// Cancellable variant of [`build_spin_blast_profile`].
pub fn build_spin_blast_profile_cancellable<F: Fn() -> bool + Sync>(
    db: &Database,
    player_id: u64,
    cfg: &SpinBlastConfig,
    is_cancelled: &F,
) -> Result<SpinBlastProfileReport> {
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    let info = db
        .get_player(player_id)?
        .ok_or_else(|| AntiFraudError::PlayerNotFound(format!("player_id={player_id}")))?;

    let lo_bb = cfg.min_stack_bb.min(cfg.max_stack_bb);
    let hi_bb = cfg.min_stack_bb.max(cfg.max_stack_bb);

    // When `only_blast_spin_format` is enabled, push `GameFormat::BlastSpin` into the compiled
    // filter so `segment_may_match(hdr)` skips entire non-spin segments before any CSR/event I/O.
    let eff_query: QueryFilter = if cfg.only_blast_spin_format {
        if !cfg.query.game_formats.is_empty()
            && !cfg.query.game_formats.contains(&GameFormat::BlastSpin)
        {
            return Ok(SpinBlastProfileReport {
                player_id,
                player_name: info.name,
                room: Room::from_u8(info.room_id).as_str().to_string(),
                total_hands: 0,
                qualified_spots: 0,
                games_reconstructed: 0,
                reconstruction_method: "none".to_string(),
                cev_per_game: None,
                net_chips_per_game_mean: None,
                net_chips_per_game: HonestSummary::default(),
                ev_chips_per_game: HonestSummary::default(),
                entropy_summary: HonestSummary::default(),
                spot_buckets: Vec::new(),
                combo_entropies: Vec::new(),
                action_cells: BTreeMap::new(),
                games: Vec::new(),
            });
        }
        let mut q = cfg.query.clone();
        q.game_formats = vec![GameFormat::BlastSpin];
        q
    } else {
        cfg.query.clone()
    };
    let compiled = eff_query.compile(&Subject::player(player_id));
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

    type SpinProfileCand = (u32, u8, &'static str, &'static str, &'static str, u8, [u8; 6]);
    struct SpinProfileSegPrep {
        total_hands: u64,
        chain_samples: Vec<HandChainSample>,
        ev_candidates: Vec<SpinProfileCand>,
        sidecar_acc: SpinBlastSegAcc,
    }

    let seg_preps: Vec<SpinProfileSegPrep> = antifraud_pool().install(|| {
        candidate_segs
            .par_iter()
            .map(|seg| -> Result<SpinProfileSegPrep> {
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let mut prep = SpinProfileSegPrep {
                    total_hands: 0,
                    chain_samples: Vec::new(),
                    ev_candidates: Vec::new(),
                    sidecar_acc: SpinBlastSegAcc::default(),
                };
                let recs = seg.read_player_hands_ephemeral(player_id)?;
                if recs.is_empty() {
                    return Ok(prep);
                }
                let hands = seg.hands();
                let thashes = seg.tournament_hashes_slice();
                let sidecar = AntifraudSidecarView::open(seg, true, true)
                    .or_else(|| AntifraudSidecarView::open(seg, true, false));
                prep.chain_samples.reserve(recs.len());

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
                    if !(2..=6).contains(&hand.n_players) {
                        continue;
                    }
                    if cfg.only_blast_spin_format
                        && GameFormat::from_u8(hand.format) != GameFormat::BlastSpin
                    {
                        continue;
                    }
                    if has_overlays {
                        overlays.apply(&mut rec);
                    }
                    if !compiled.matches_hand(hand, &rec) {
                        continue;
                    }

                    prep.total_hands += 1;
                    let thash = thashes
                        .and_then(|sl| sl.get(rec.hand_local_idx as usize).copied())
                        .unwrap_or(0);
                    prep.chain_samples.push(HandChainSample {
                        timestamp_utc: hand.timestamp_utc,
                        hand_uid: hand.hand_uid,
                        room_hand_id_num: seg.room_hand_id_u64(rec.hand_local_idx),
                        tournament_hash: thash,
                        n_players: hand.n_players,
                        starting_stack: rec.starting_stack,
                        net_units: rec.net_units,
                        ev_net_units: rec.ev_net_units,
                    });

                    if hand.event_count > 0 {
                        // Exact zero-event skips:
                        // 1) BB walk with no VPIP -> zero preflop decisions.
                        // 2) `eff_stack_at_decision <= own_stack_before <= starting_stack`, so if
                        //    `starting_stack` rounds below `lo_bb` (or `<= 0`), `stack_bb < lo_bb` is guaranteed.
                        let is_walk = (rec.preflop_flags & pf_flags::BB_WALK) != 0
                            && (rec.preflop_flags & pf_flags::VPIP) == 0;
                        let bb = hand.bb_units.max(1);
                        let stack_above_lo = rec.starting_stack > 0
                            && ((rec.starting_stack as i128 * 2 + bb as i128) / (2 * bb as i128))
                                >= lo_bb as i128;
                        if !is_walk && stack_above_lo {
                            if let Some((tbl, pos_str, grp)) =
                                classify_spot(hand.n_players, Position::from_u8(rec.position))
                            {
                                let resolved = sidecar.as_ref().map_or(
                                    SidecarPreflopResult::NeedFallback,
                                    |sc| {
                                        eval_first_preflop_decision_from_sidecar(
                                            sc,
                                            hand,
                                            rec.hand_local_idx as usize,
                                            rec.seat_idx,
                                            bb,
                                            Some(hi_bb),
                                        )
                                    },
                                );
                                match resolved {
                                    SidecarPreflopResult::Bucket(stack_bb, act_bucket) => {
                                        if stack_bb >= lo_bb && stack_bb <= hi_bb {
                                            let slot = prep
                                                .sidecar_acc
                                                .spot_counts
                                                .entry((tbl, pos_str, grp, stack_bb))
                                                .or_insert([0; 4]);
                                            slot[act_bucket] += 1;
                                            if rec.hole_len == 2 {
                                                if let Some(c169) = Card::matrix_169_index(
                                                    Card(rec.hole_cards[0]),
                                                    Card(rec.hole_cards[1]),
                                                ) {
                                                    let c_slot = prep
                                                        .sidecar_acc
                                                        .combo_counts
                                                        .entry((grp, stack_bb, c169))
                                                        .or_insert([0; 4]);
                                                    c_slot[act_bucket] += 1;
                                                }
                                            }
                                        }
                                    }
                                    SidecarPreflopResult::NoMatch => {}
                                    SidecarPreflopResult::NeedFallback => {
                                        prep.ev_candidates.push((
                                            rec.hand_local_idx,
                                            rec.seat_idx,
                                            tbl,
                                            pos_str,
                                            grp,
                                            rec.hole_len,
                                            rec.hole_cards,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }

                if !prep.ev_candidates.is_empty() {
                    prep.ev_candidates.sort_unstable_by_key(|x| (x.0, x.1));
                }
                Ok(prep)
            })
            .collect::<Result<Vec<_>>>()
    })?;

    let mut total_hands = 0u64;
    let total_chain_cap: usize = seg_preps.iter().map(|p| p.chain_samples.len()).sum();
    let mut chain_samples: Vec<HandChainSample> = Vec::with_capacity(total_chain_cap);
    let mut chunk_tasks: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut seg_cands: Vec<Vec<SpinProfileCand>> = Vec::with_capacity(seg_preps.len());
    let mut spot_counts: HashMap<(&'static str, &'static str, &'static str, u32), [u64; 4]> =
        HashMap::new();
    let mut combo_counts: HashMap<(&'static str, u32, u8), [u64; 4]> = HashMap::new();
    for (seg_idx, prep) in seg_preps.into_iter().enumerate() {
        total_hands += prep.total_hands;
        chain_samples.extend(prep.chain_samples);
        for (k, v) in prep.sidecar_acc.spot_counts {
            let d = spot_counts.entry(k).or_insert([0; 4]);
            for i in 0..4 {
                d[i] += v[i];
            }
        }
        for (k, v) in prep.sidecar_acc.combo_counts {
            let d = combo_counts.entry(k).or_insert([0; 4]);
            for i in 0..4 {
                d[i] += v[i];
            }
        }
        if !prep.ev_candidates.is_empty() {
            for (s, e, last_b) in
                split_sorted_into_block_chunks(candidate_segs[seg_idx], &prep.ev_candidates, |x| {
                    x.0
                })
            {
                chunk_tasks.push((seg_idx, s, e, last_b));
            }
        }
        seg_cands.push(prep.ev_candidates);
    }

    if !chunk_tasks.is_empty() {
        let ev_acc: SpinBlastSegAcc = antifraud_pool().install(|| {
            chunk_tasks
                .par_iter()
                .try_fold(
                    || (EventSuperchunkScratch::new(), SpinBlastSegAcc::default()),
                    |(mut scratch, mut acc), &(seg_idx, start, end, last_b)| -> Result<(EventSuperchunkScratch, SpinBlastSegAcc)> {
                        let seg = candidate_segs[seg_idx];
                        let slice = &seg_cands[seg_idx][start..end];
                        for_each_hand_events_in_chunk(
                            seg,
                            slice,
                            last_b,
                            &mut scratch,
                            is_cancelled,
                            |x| x.0,
                            |&(_h_idx, seat_idx, tbl, pos_str, grp, hole_len, hole_cards),
                             hand,
                             ev_slice| {
                                let Some((stack_bb, act_bucket)) = first_preflop_decision_bucket(
                                    ev_slice,
                                    seat_idx,
                                    hand.bb_units.max(1),
                                ) else {
                                    return;
                                };
                                if stack_bb < lo_bb || stack_bb > hi_bb {
                                    return;
                                }
                                let slot = acc
                                    .spot_counts
                                    .entry((tbl, pos_str, grp, stack_bb))
                                    .or_insert([0; 4]);
                                slot[act_bucket] += 1;

                                if hole_len == 2 {
                                    if let Some(c169) = Card::matrix_169_index(
                                        Card(hole_cards[0]),
                                        Card(hole_cards[1]),
                                    ) {
                                        let c_slot = acc
                                            .combo_counts
                                            .entry((grp, stack_bb, c169))
                                            .or_insert([0; 4]);
                                        c_slot[act_bucket] += 1;
                                    }
                                }
                            },
                        )?;
                        Ok((scratch, acc))
                    },
                )
                .map(|r| r.map(|(_, acc)| acc))
                .try_reduce(SpinBlastSegAcc::default, |mut a, b| {
                    for (k, v) in b.spot_counts {
                        let d = a.spot_counts.entry(k).or_insert([0; 4]);
                        for i in 0..4 {
                            d[i] += v[i];
                        }
                    }
                    for (k, v) in b.combo_counts {
                        let d = a.combo_counts.entry(k).or_insert([0; 4]);
                        for i in 0..4 {
                            d[i] += v[i];
                        }
                    }
                    Ok(a)
                })
        })?;
        for (k, v) in ev_acc.spot_counts {
            let d = spot_counts.entry(k).or_insert([0; 4]);
            for i in 0..4 {
                d[i] += v[i];
            }
        }
        for (k, v) in ev_acc.combo_counts {
            let d = combo_counts.entry(k).or_insert([0; 4]);
            for i in 0..4 {
                d[i] += v[i];
            }
        }
    }

    let mut spot_buckets: Vec<SpinBlastSpotBucket> = Vec::with_capacity(spot_counts.len());
    let mut action_cells: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut qualified_spots = 0u64;

    for ((tbl, pos_str, grp, bb_val), cnt) in spot_counts {
        let opps: u64 = cnt.iter().sum();
        qualified_spots += opps;
        let spot_key = format!("{grp}::{bb_val}bb");
        action_cells.insert(spot_key.clone(), cnt.to_vec());
        spot_buckets.push(SpinBlastSpotBucket {
            table_state: tbl.to_string(),
            position: pos_str.to_string(),
            spot_key,
            eff_stack_bb: bb_val,
            opps,
            fold: cnt[0],
            limp: cnt[1],
            min_raise: cnt[2],
            jam: cnt[3],
            shannon_entropy_bits: shannon_entropy_4(&cnt),
        });
    }
    spot_buckets.sort_by(|a, b| {
        a.table_state
            .cmp(&b.table_state)
            .then_with(|| a.position.cmp(&b.position))
            .then_with(|| b.eff_stack_bb.cmp(&a.eff_stack_bb))
    });

    let mut combo_entropies: Vec<SpinBlastComboEntropy> = Vec::new();
    let mut entropy_vals: Vec<f64> = Vec::new();
    for ((grp, bb_val, c169), cnt) in combo_counts {
        let opps: u64 = cnt.iter().sum();
        if opps < cfg.min_cell_n {
            continue;
        }
        let ent = shannon_entropy_4(&cnt);
        entropy_vals.push(ent);
        combo_entropies.push(SpinBlastComboEntropy {
            spot_group: grp.to_string(),
            eff_stack_bb: bb_val,
            combo_idx: c169,
            combo_label: matrix_169_label(c169),
            opps,
            counts: cnt,
            shannon_entropy_bits: ent,
        });
    }
    combo_entropies.sort_by(|a, b| {
        a.spot_group
            .cmp(&b.spot_group)
            .then_with(|| b.eff_stack_bb.cmp(&a.eff_stack_bb))
            .then_with(|| a.combo_idx.cmp(&b.combo_idx))
    });

    let (all_chains, reconstruction_method) =
        reconstruct_spin_games(chain_samples, cfg.max_game_gap_secs);
    let net_vals: Vec<f64> = all_chains.iter().map(|c| c.net_chips).collect();
    let ev_vals: Vec<f64> = all_chains.iter().map(|c| c.ev_chips).collect();
    let net_chips_per_game = HonestSummary::from_slice(&net_vals);
    let ev_chips_per_game = HonestSummary::from_slice(&ev_vals);
    let games_reconstructed = all_chains.len();
    let games = if cfg.max_games_listed > 0 && all_chains.len() > cfg.max_games_listed {
        all_chains[all_chains.len() - cfg.max_games_listed..].to_vec()
    } else if cfg.max_games_listed == 0 {
        Vec::new()
    } else {
        all_chains
    };

    Ok(SpinBlastProfileReport {
        player_id,
        player_name: info.name,
        room: Room::from_u8(info.room_id).as_str().to_string(),
        total_hands,
        qualified_spots,
        games_reconstructed,
        reconstruction_method,
        cev_per_game: ev_chips_per_game.mean,
        net_chips_per_game_mean: net_chips_per_game.mean,
        net_chips_per_game,
        ev_chips_per_game,
        entropy_summary: HonestSummary::from_slice(&entropy_vals),
        spot_buckets,
        combo_entropies,
        action_cells,
        games,
    })
}

// ============================================================================
// Subject-Aware Spins Analytics Report (`cEV`, 3-way vs HU, Multipliers, $ ROI)
// ============================================================================

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SpinPhaseSplit {
    pub hands: u64,
    pub net_chips: f64,
    pub ev_chips: f64,
    pub chips_per_100: Option<f64>,
    pub ev_chips_per_100: Option<f64>,
    pub net_bb_per_100: Option<f64>,
    pub ev_bb_per_100: Option<f64>,
    pub cev_per_game: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpinFinancialSummary {
    pub summaries_matched: u64,
    pub full_results_matched: u64,
    pub itm_count: u64,
    pub win_count: u64,
    pub itm_pct: Option<f64>,
    pub win_pct: Option<f64>,
    pub total_buyin_usd: f64,
    pub total_won_usd: f64,
    pub net_profit_usd: f64,
    pub roi_pct: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpinBuyinRow {
    pub label: String,
    pub buyin_cents: i32,
    pub buyin_currency: String,
    pub currency_symbol: String,
    pub tournaments: u64,
    pub hands: u64,
    pub cev_per_game: Option<f64>,
    pub net_chips_per_game: Option<f64>,
    pub full_results_matched: u64,
    pub roi_pct: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpinMultiplierRow {
    pub key: String,
    pub label: String,
    pub tournaments: u64,
    pub share_pct: Option<f64>,
    pub hands: u64,
    pub cev_per_game: Option<f64>,
    pub net_chips_per_game: Option<f64>,
    pub full_results_matched: u64,
    pub win_pct: Option<f64>,
    pub roi_pct: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpinStackBracketRow {
    pub table_state: String,
    pub position: String,
    pub bracket: String,
    pub opps: u64,
    pub fold_pct: Option<f64>,
    pub limp_pct: Option<f64>,
    pub min_raise_pct: Option<f64>,
    pub jam_pct: Option<f64>,
    pub sample_hand_uids: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpinGameRow {
    pub room: String,
    pub tournament_id: String,
    pub tournament_hash: String,
    pub title: String,
    pub hands: u64,
    pub first_timestamp_utc: i64,
    pub last_timestamp_utc: i64,
    pub buyin_cents: i32,
    pub currency_symbol: String,
    pub buyin_usd: Option<f64>,
    pub multiplier_x100: Option<u32>,
    pub total_prize_pool_cents: Option<u64>,
    pub hero_place: Option<u32>,
    pub hero_prize_cents: Option<u64>,
    pub hero_prize_usd: Option<f64>,
    pub net_chips: f64,
    pub ev_chips: f64,
    pub net_bb: f64,
    pub ev_bb: f64,
    pub sample_hand_uids: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpinAnalyticsReport {
    pub subject_label: String,
    pub is_pool_mode: bool,
    pub eval_ms: f64,
    pub tournaments_count: u64,
    pub total_hands: u64,
    pub hands_per_game_mean: Option<f64>,
    pub total_net_chips: f64,
    pub total_ev_chips: f64,
    pub total_net_bb: f64,
    pub total_ev_bb: f64,
    pub cev_per_game: Option<f64>,
    pub net_chips_per_game: Option<f64>,
    pub ev_diff_per_game: Option<f64>,
    pub chips_per_100: Option<f64>,
    pub ev_chips_per_100: Option<f64>,
    pub cev_std_dev: Option<f64>,
    pub cev_min: Option<f64>,
    pub cev_max: Option<f64>,
    #[serde(default)]
    pub five_six_way: SpinPhaseSplit,
    #[serde(default)]
    pub four_way: SpinPhaseSplit,
    pub three_way: SpinPhaseSplit,
    pub hu: SpinPhaseSplit,
    pub financial: SpinFinancialSummary,
    pub by_buyin: Vec<SpinBuyinRow>,
    pub by_multiplier: Vec<SpinMultiplierRow>,
    pub stack_brackets: Vec<SpinStackBracketRow>,
    pub games: Vec<SpinGameRow>,
}

#[inline]
fn spin_currency_symbol(c: Currency) -> &'static str {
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

#[inline]
fn spin_currency_code(c: Currency) -> &'static str {
    match c {
        Currency::Chips => "CHIPS",
        Currency::Usd => "USD",
        Currency::Eur => "EUR",
        Currency::Gbp => "GBP",
        Currency::Usdt => "USDT",
        Currency::Cny => "CNY",
        Currency::Cad => "CAD",
        Currency::Brl => "BRL",
        Currency::Rub => "RUB",
        Currency::Other => "OTHER",
    }
}

#[inline]
fn spin_cents_to_usd(cents: u64, cur: Currency) -> f64 {
    if cents <= i32::MAX as u64 {
        cur.buyin_to_usd_cents(cents as i32) as f64 / 100.0
    } else {
        let per_10k_usd = cur.buyin_to_usd_cents(1_000_000) as f64 / 1_000_000.0;
        (cents as f64 / 100.0) * per_10k_usd
    }
}

#[inline]
fn spin_format_buyin_label(cents: i32, cur: Currency) -> String {
    if cents <= 0 {
        return "Unknown".to_string();
    }
    let sym = spin_currency_symbol(cur);
    let whole = cents / 100;
    let rem = cents % 100;
    if rem == 0 {
        if sym.is_empty() {
            format!("{whole}")
        } else {
            format!("{sym}{whole}")
        }
    } else if sym.is_empty() {
        format!("{:.2}", cents as f64 / 100.0)
    } else {
        format!("{sym}{:.2}", cents as f64 / 100.0)
    }
}

#[inline]
fn spin_stack_bracket(bb_round: u32) -> &'static str {
    match bb_round {
        0..=6 => "0-6",
        7..=10 => "6-10",
        11..=14 => "10-14",
        15..=18 => "14-18",
        _ => "18-25+",
    }
}

#[inline]
fn spin_multiplier_bucket(mult_x100: Option<u32>) -> (&'static str, &'static str, u8) {
    match mult_x100 {
        Some(m) if (150..=250).contains(&m) => ("2x", "2x", 0),
        Some(m) if (251..=350).contains(&m) => ("3x", "3x", 1),
        Some(m) if (351..=550).contains(&m) => ("4x_5x", "4x–5x", 2),
        Some(m) if (551..=1050).contains(&m) => ("6x_10x", "6x–10x", 3),
        Some(m) if (1051..=2550).contains(&m) => ("11x_25x", "11x–25x", 4),
        Some(m) if m > 2550 => ("25x_plus", "25x+", 5),
        _ => ("unknown", "Unknown", 6),
    }
}

#[derive(Clone, Copy, Default)]
struct SpinRawHandSample {
    hand_uid: u64,
    timestamp_utc: i64,
    room_id: u8,
    tournament_hash: u64,
    room_hand_id_num: u64,
    n_players: u8,
    buyin_cents: i32,
    buyin_currency: u8,
    starting_stack: i64,
    net_units: i64,
    ev_net_units: i64,
    bb_units: i64,
    player_id: u64,
    is_hero_flag: bool,
}

#[derive(Default)]
struct SpinAnalyticsSegAcc {
    total_hands: u64,
    five_six_way_hands: u64,
    five_six_way_net_units: i128,
    five_six_way_ev_units: i128,
    five_six_way_net_bb: f64,
    five_six_way_ev_bb: f64,
    four_way_hands: u64,
    four_way_net_units: i128,
    four_way_ev_units: i128,
    four_way_net_bb: f64,
    four_way_ev_bb: f64,
    three_way_hands: u64,
    three_way_net_units: i128,
    three_way_ev_units: i128,
    three_way_net_bb: f64,
    three_way_ev_bb: f64,
    hu_hands: u64,
    hu_net_units: i128,
    hu_ev_units: i128,
    hu_net_bb: f64,
    hu_ev_bb: f64,
    total_net_units: i128,
    total_ev_units: i128,
    total_net_bb: f64,
    total_ev_bb: f64,
    pool_tournaments: HashSet<(u8, u64)>,
    hand_samples: Vec<SpinRawHandSample>,
}

/// Build a subject-aware Spin & Go / Twister / BLAST analytics report strictly within
/// `GameFormat::BlastSpin`, joining `meta.sqlite::tournament_summaries` for multipliers and `$ ROI`.
/// Never computes medians (uses mean, sum, `n`, `std_dev`, `min..max`).
pub fn build_spin_analytics_report_cancellable<F: Fn() -> bool + Sync>(
    db: &Database,
    subject: &Subject,
    subject_label: String,
    filter: &QueryFilter,
    max_games_listed: usize,
    is_cancelled: &F,
) -> Result<SpinAnalyticsReport> {
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    let t0 = Instant::now();
    let is_pool_mode = matches!(subject, Subject::AllPlayers | Subject::RoomFilter(_))
        || matches!(subject, Subject::Cohort { player_ids, .. } if player_ids.len() > 64);

    let mut forced_filter = filter.clone();
    forced_filter.game_formats = vec![GameFormat::BlastSpin];
    let compiled = forced_filter.compile(subject);
    let overlays = db.card_overlay_view();
    let has_overlays = db.has_overlays();
    let apply_overlays = compiled.only_with_hole_cards && has_overlays;
    let has_tombstones = db.has_tombstoned_uploads();
    let summaries_map: HashMap<(u8, u64), TournamentSummaryRecord> =
        db.get_tournament_summaries_map().unwrap_or_default();

    let alias_map: Option<HashMap<u64, Vec<(Option<i64>, Option<i64>)>>> = match subject {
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
    let cohort_set: Option<HashSet<u64>> = match subject {
        Subject::Cohort { player_ids, .. } => Some(player_ids.iter().copied().collect()),
        _ => None,
    };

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
            match subject {
                Subject::SinglePlayer(pid) => seg.player_csr_entry(*pid).is_some(),
                Subject::Cohort { player_ids, .. } if player_ids.len() <= 32 => player_ids
                    .iter()
                    .any(|&pid| seg.player_csr_entry(pid).is_some()),
                Subject::Alias { .. }
                    if alias_map.as_ref().is_some_and(|m| m.len() <= 32) =>
                {
                    alias_map
                        .as_ref()
                        .is_some_and(|m| m.keys().any(|&pid| seg.player_csr_entry(pid).is_some()))
                }
                _ => true,
            }
        })
        .collect();

    type SpinAnCand = (u32, u8, &'static str, &'static str);
    type BracketKey = (&'static str, &'static str, &'static str);
    type BracketVal = ([u64; 4], Vec<(usize, u32, u64)>);

    let merge_uids = |dst: &mut Vec<(usize, u32, u64)>, src: Vec<(usize, u32, u64)>| {
        if src.is_empty() {
            return;
        }
        dst.extend(src);
        dst.sort_unstable_by_key(|&(si, hi, _)| (si, hi));
        let mut deduped: Vec<(usize, u32, u64)> = Vec::with_capacity(dst.len().min(25));
        for item in dst.drain(..) {
            if deduped.len() >= 25 {
                break;
            }
            if !deduped.iter().any(|x| x.2 == item.2) {
                deduped.push(item);
            }
        }
        *dst = deduped;
    };

    let partials: Vec<(SpinAnalyticsSegAcc, Vec<SpinAnCand>, HashMap<BracketKey, BracketVal>)> =
        antifraud_pool().install(|| {
            candidate_segs
                .par_iter()
                .enumerate()
                .map(
                    |(seg_idx, seg)| -> Result<(
                        SpinAnalyticsSegAcc,
                        Vec<SpinAnCand>,
                        HashMap<BracketKey, BracketVal>,
                    )> {
                        if is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        let mut acc = SpinAnalyticsSegAcc::default();
                        let hands = seg.hands();
                        let thashes = seg.tournament_hashes_slice();
                        let sidecar = AntifraudSidecarView::open(seg, true, true)
                            .or_else(|| AntifraudSidecarView::open(seg, true, false));
                        let mut ev_candidates: Vec<SpinAnCand> = Vec::new();
                        let mut sidecar_brackets: HashMap<BracketKey, BracketVal> = HashMap::new();

                let mut process_rec = |mut rec: PlayerHandRec| {
                    if has_tombstones && db.is_upload_tombstoned(rec.upload_id) {
                        return;
                    }
                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                        return;
                    };
                    if has_tombstones && db.is_upload_tombstoned(hand.upload_id) {
                        return;
                    }
                    match subject {
                        Subject::SinglePlayer(pid) => {
                            if rec.player_id != *pid {
                                return;
                            }
                        }
                        Subject::Alias { .. } => {
                            let ok = alias_map.as_ref().is_some_and(|m| {
                                m.get(&rec.player_id).is_some_and(|ranges| {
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
                                .is_some_and(|s| s.contains(&rec.player_id))
                            {
                                return;
                            }
                        }
                        Subject::AllPlayers | Subject::RoomFilter(_) => {}
                    }
                    if apply_overlays {
                        overlays.apply(&mut rec);
                    }
                    if !compiled.matches_hand(hand, &rec) {
                        return;
                    }

                    acc.total_hands += 1;
                    let bb_f = hand.bb_units.max(1) as f64;
                    let net_bb = (rec.net_units as f64) / bb_f;
                    let ev_bb = (rec.ev_net_units as f64) / bb_f;
                    acc.total_net_units += rec.net_units as i128;
                    acc.total_ev_units += rec.ev_net_units as i128;
                    acc.total_net_bb += net_bb;
                    acc.total_ev_bb += ev_bb;

                    if hand.n_players >= 5 {
                        acc.five_six_way_hands += 1;
                        acc.five_six_way_net_units += rec.net_units as i128;
                        acc.five_six_way_ev_units += rec.ev_net_units as i128;
                        acc.five_six_way_net_bb += net_bb;
                        acc.five_six_way_ev_bb += ev_bb;
                    } else if hand.n_players == 4 {
                        acc.four_way_hands += 1;
                        acc.four_way_net_units += rec.net_units as i128;
                        acc.four_way_ev_units += rec.ev_net_units as i128;
                        acc.four_way_net_bb += net_bb;
                        acc.four_way_ev_bb += ev_bb;
                    } else if hand.n_players == 3 {
                        acc.three_way_hands += 1;
                        acc.three_way_net_units += rec.net_units as i128;
                        acc.three_way_ev_units += rec.ev_net_units as i128;
                        acc.three_way_net_bb += net_bb;
                        acc.three_way_ev_bb += ev_bb;
                    } else if hand.n_players == 2 {
                        acc.hu_hands += 1;
                        acc.hu_net_units += rec.net_units as i128;
                        acc.hu_ev_units += rec.ev_net_units as i128;
                        acc.hu_net_bb += net_bb;
                        acc.hu_ev_bb += ev_bb;
                    }

                    let thash = thashes
                        .and_then(|sl| sl.get(rec.hand_local_idx as usize).copied())
                        .unwrap_or(0);
                    if is_pool_mode {
                        if thash != 0 {
                            acc.pool_tournaments.insert((hand.room_id, thash));
                        }
                    } else {
                        acc.hand_samples.push(SpinRawHandSample {
                            hand_uid: hand.hand_uid,
                            timestamp_utc: hand.timestamp_utc,
                            room_id: hand.room_id,
                            tournament_hash: thash,
                            room_hand_id_num: seg.room_hand_id_u64(rec.hand_local_idx),
                            n_players: hand.n_players,
                            buyin_cents: hand.buyin_cents,
                            buyin_currency: hand.buyin_currency,
                            starting_stack: rec.starting_stack,
                            net_units: rec.net_units,
                            ev_net_units: rec.ev_net_units,
                            bb_units: hand.bb_units,
                            player_id: rec.player_id,
                            is_hero_flag: (rec.preflop_flags & pf_flags::IS_HERO) != 0,
                        });
                    }

                    if hand.event_count > 0 {
                        let is_walk = (rec.preflop_flags & pf_flags::BB_WALK) != 0
                            && (rec.preflop_flags & pf_flags::VPIP) == 0;
                        if !is_walk {
                            if let Some((tbl, pos_str, _)) =
                                classify_spot(hand.n_players, Position::from_u8(rec.position))
                            {
                                let resolved = sidecar.as_ref().map_or(
                                    SidecarPreflopResult::NeedFallback,
                                    |sc| {
                                        eval_first_preflop_decision_from_sidecar(
                                            sc,
                                            hand,
                                            rec.hand_local_idx as usize,
                                            rec.seat_idx,
                                            hand.bb_units.max(1),
                                            None,
                                        )
                                    },
                                );
                                match resolved {
                                    SidecarPreflopResult::Bucket(stack_bb, act_bucket) => {
                                        let br = spin_stack_bracket(stack_bb);
                                        let entry = sidecar_brackets
                                            .entry((tbl, pos_str, br))
                                            .or_insert_with(|| ([0; 4], Vec::new()));
                                        entry.0[act_bucket] += 1;
                                        if !entry.1.iter().any(|x| x.2 == hand.hand_uid) {
                                            if entry.1.len() < 25 {
                                                entry.1.push((
                                                    seg_idx,
                                                    rec.hand_local_idx,
                                                    hand.hand_uid,
                                                ));
                                            } else {
                                                // Keep bounded top-25 smallest `(seg_idx, h_idx)` even if CSR order isn't ascending.
                                                let key = (seg_idx, rec.hand_local_idx);
                                                if let Some((worst_pos, _)) = entry
                                                    .1
                                                    .iter()
                                                    .enumerate()
                                                    .max_by_key(|(_, x)| (x.0, x.1))
                                                {
                                                    let worst = entry.1[worst_pos];
                                                    if key < (worst.0, worst.1) {
                                                        entry.1[worst_pos] = (
                                                            seg_idx,
                                                            rec.hand_local_idx,
                                                            hand.hand_uid,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    SidecarPreflopResult::NoMatch => {}
                                    SidecarPreflopResult::NeedFallback => {
                                        ev_candidates.push((
                                            rec.hand_local_idx,
                                            rec.seat_idx,
                                            tbl,
                                            pos_str,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                };

                match subject {
                    Subject::SinglePlayer(pid) => {
                        let recs = seg.read_player_hands_ephemeral(*pid)?;
                        for (idx, rec) in recs.into_iter().enumerate() {
                            if (idx & 0xFF) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                            }
                            process_rec(rec);
                        }
                    }
                    Subject::Cohort { player_ids, .. } if player_ids.len() <= 32 => {
                        let members: Vec<(u64, Option<i64>, Option<i64>)> =
                            player_ids.iter().map(|&pid| (pid, None, None)).collect();
                        let recs = crate::behavioral::read_multi_player_hands_polled(
                            seg,
                            &members,
                            0,
                            is_cancelled,
                            |_, _, _| true,
                        )?;
                        for (idx, rec) in recs.into_iter().enumerate() {
                            if (idx & 0xFF) == 0 && is_cancelled() {
                                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                            }
                            process_rec(rec);
                        }
                    }
                    Subject::Alias { .. }
                        if alias_map.as_ref().is_some_and(|m| m.len() <= 32) =>
                    {
                        if let Some(ref m) = alias_map {
                            let members: Vec<(u64, Option<i64>, Option<i64>)> =
                                m.keys().map(|&pid| (pid, None, None)).collect();
                            let recs = crate::behavioral::read_multi_player_hands_polled(
                                seg,
                                &members,
                                0,
                                is_cancelled,
                                |_, _, _| true,
                            )?;
                            for (idx, rec) in recs.into_iter().enumerate() {
                                if (idx & 0xFF) == 0 && is_cancelled() {
                                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                                }
                                process_rec(rec);
                            }
                        }
                    }
                    _ => {
                        let cancel_flag = AtomicBool::new(false);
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
                                for raw_rec in blk {
                                    process_rec(*raw_rec);
                                }
                            },
                        );
                        if cancelled || matches!(bulk_res, Err(pd_storage::StorageError::Cancelled))
                        {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        bulk_res?;
                    }
                }

                if !ev_candidates.is_empty() {
                    ev_candidates.sort_unstable_by_key(|x| (x.0, x.1));
                }
                Ok((acc, ev_candidates, sidecar_brackets))
            })
            .collect::<Result<Vec<_>>>()
    })?;

    let mut total_hands = 0u64;
    let mut five_six_way_hands = 0u64;
    let mut five_six_way_net_units = 0i128;
    let mut five_six_way_ev_units = 0i128;
    let mut five_six_way_net_bb = 0.0f64;
    let mut five_six_way_ev_bb = 0.0f64;
    let mut four_way_hands = 0u64;
    let mut four_way_net_units = 0i128;
    let mut four_way_ev_units = 0i128;
    let mut four_way_net_bb = 0.0f64;
    let mut four_way_ev_bb = 0.0f64;
    let mut three_way_hands = 0u64;
    let mut three_way_net_units = 0i128;
    let mut three_way_ev_units = 0i128;
    let mut three_way_net_bb = 0.0f64;
    let mut three_way_ev_bb = 0.0f64;
    let mut hu_hands = 0u64;
    let mut hu_net_units = 0i128;
    let mut hu_ev_units = 0i128;
    let mut hu_net_bb = 0.0f64;
    let mut hu_ev_bb = 0.0f64;
    let mut total_net_units = 0i128;
    let mut total_ev_units = 0i128;
    let mut total_net_bb = 0.0f64;
    let mut total_ev_bb = 0.0f64;
    let mut pool_tournaments: HashSet<(u8, u64)> = HashSet::new();
    let total_samples_cap: usize = partials.iter().map(|(p, _, _)| p.hand_samples.len()).sum();
    let mut all_samples: Vec<SpinRawHandSample> = Vec::with_capacity(total_samples_cap);
    let mut chunk_tasks: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut seg_cands: Vec<Vec<SpinAnCand>> = Vec::with_capacity(partials.len());
    let mut brackets_raw: HashMap<BracketKey, BracketVal> = HashMap::new();

    for (seg_idx, (p, cands, sc_brackets)) in partials.into_iter().enumerate() {
        total_hands += p.total_hands;
        five_six_way_hands += p.five_six_way_hands;
        five_six_way_net_units += p.five_six_way_net_units;
        five_six_way_ev_units += p.five_six_way_ev_units;
        five_six_way_net_bb += p.five_six_way_net_bb;
        five_six_way_ev_bb += p.five_six_way_ev_bb;
        four_way_hands += p.four_way_hands;
        four_way_net_units += p.four_way_net_units;
        four_way_ev_units += p.four_way_ev_units;
        four_way_net_bb += p.four_way_net_bb;
        four_way_ev_bb += p.four_way_ev_bb;
        three_way_hands += p.three_way_hands;
        three_way_net_units += p.three_way_net_units;
        three_way_ev_units += p.three_way_ev_units;
        three_way_net_bb += p.three_way_net_bb;
        three_way_ev_bb += p.three_way_ev_bb;
        hu_hands += p.hu_hands;
        hu_net_units += p.hu_net_units;
        hu_ev_units += p.hu_ev_units;
        hu_net_bb += p.hu_net_bb;
        hu_ev_bb += p.hu_ev_bb;
        total_net_units += p.total_net_units;
        total_ev_units += p.total_ev_units;
        total_net_bb += p.total_net_bb;
        total_ev_bb += p.total_ev_bb;
        if is_pool_mode {
            pool_tournaments.extend(p.pool_tournaments);
        } else {
            all_samples.extend(p.hand_samples);
        }
        for (k, (cnt, uids)) in sc_brackets {
            let e = brackets_raw.entry(k).or_insert_with(|| ([0; 4], Vec::new()));
            for i in 0..4 {
                e.0[i] += cnt[i];
            }
            merge_uids(&mut e.1, uids);
        }
        if !cands.is_empty() {
            for (s, e, last_b) in
                split_sorted_into_block_chunks(candidate_segs[seg_idx], &cands, |x| x.0)
            {
                chunk_tasks.push((seg_idx, s, e, last_b));
            }
        }
        seg_cands.push(cands);
    }

    // Phase 2: fine-grained 32-block superchunk parallel event decoding for any remaining fallback hands.
    if !chunk_tasks.is_empty() {
        let fb_brackets = antifraud_pool().install(|| {
            chunk_tasks
                .par_iter()
                .try_fold(
                    || (EventSuperchunkScratch::new(), HashMap::<BracketKey, BracketVal>::new()),
                    |(mut scratch, mut bmap), &(seg_idx, start, end, last_b)| -> Result<(EventSuperchunkScratch, HashMap<BracketKey, BracketVal>)> {
                        let seg = candidate_segs[seg_idx];
                        let slice = &seg_cands[seg_idx][start..end];
                        for_each_hand_events_in_chunk(
                            seg,
                            slice,
                            last_b,
                            &mut scratch,
                            is_cancelled,
                            |x| x.0,
                            |&(h_idx, seat_idx, tbl, pos_str), hand, ev_slice| {
                                if let Some((stack_bb, act_bucket)) = first_preflop_decision_bucket(
                                    ev_slice,
                                    seat_idx,
                                    hand.bb_units.max(1),
                                ) {
                                    let br = spin_stack_bracket(stack_bb);
                                    let entry = bmap
                                        .entry((tbl, pos_str, br))
                                        .or_insert_with(|| ([0; 4], Vec::new()));
                                    entry.0[act_bucket] += 1;
                                    // Within a chunk `(seg_idx, h_idx)` is monotonic ascending,
                                    // so keep the first 25 distinct UIDs in this chunk.
                                    if entry.1.len() < 25
                                        && !entry.1.last().is_some_and(|x| x.2 == hand.hand_uid)
                                    {
                                        entry.1.push((seg_idx, h_idx, hand.hand_uid));
                                    }
                                }
                            },
                        )?;
                        Ok((scratch, bmap))
                    },
                )
                .map(|r| r.map(|(_, bmap)| bmap))
                .try_reduce(HashMap::new, |mut a, b| {
                    for (k, (cnt, uids)) in b {
                        let e = a.entry(k).or_insert_with(|| ([0; 4], Vec::new()));
                        for i in 0..4 {
                            e.0[i] += cnt[i];
                        }
                        merge_uids(&mut e.1, uids);
                    }
                    Ok(a)
                })
        })?;
        for (k, (cnt, uids)) in fb_brackets {
            let e = brackets_raw.entry(k).or_insert_with(|| ([0; 4], Vec::new()));
            for i in 0..4 {
                e.0[i] += cnt[i];
            }
            merge_uids(&mut e.1, uids);
        }
    }

    let brackets_agg: HashMap<BracketKey, ([u64; 4], Vec<u64>)> = brackets_raw
        .into_iter()
        .map(|(k, (cnt, mut uids))| {
            uids.sort_unstable_by_key(|&(si, hi, _)| (si, hi));
            let mut out = Vec::with_capacity(uids.len().min(25));
            for (_, _, u) in uids {
                if out.len() >= 25 {
                    break;
                }
                if !out.contains(&u) {
                    out.push(u);
                }
            }
            (k, (cnt, out))
        })
        .collect();

    let scale = UNIT_SCALE as f64;
    let total_net_chips = (total_net_units as f64) / scale;
    let total_ev_chips = (total_ev_units as f64) / scale;

    struct GameAcc {
        hands: u64,
        first_ts: i64,
        last_ts: i64,
        buyin_cents: i32,
        buyin_currency: u8,
        net_units: i128,
        ev_units: i128,
        net_bb: f64,
        ev_bb: f64,
        saw_hero_flag: bool,
        player_ids: Vec<u64>,
        sample_uids: Vec<u64>,
    }

    struct GameRowWithMeta {
        cur_u8: u8,
        summary_matched: bool,
        row: SpinGameRow,
    }

    let mut game_meta_rows: Vec<GameRowWithMeta> = Vec::new();
    let mut player_name_cache: HashMap<u64, String> = HashMap::new();
    let mut resolve_pname = |pid: u64| -> String {
        if let Some(n) = player_name_cache.get(&pid) {
            return n.clone();
        }
        let name = db
            .get_player(pid)
            .ok()
            .flatten()
            .map(|p| p.name)
            .unwrap_or_default();
        player_name_cache.insert(pid, name.clone());
        name
    };

    if !is_pool_mode {
        if all_samples.len() >= 16_384 {
            antifraud_pool().install(|| {
                all_samples
                    .par_sort_unstable_by_key(|s| (s.timestamp_utc, s.room_hand_id_num, s.hand_uid));
            });
        } else {
            all_samples
                .sort_unstable_by_key(|s| (s.timestamp_utc, s.room_hand_id_num, s.hand_uid));
        }
        let mut by_thash: HashMap<(u8, u64), GameAcc> = HashMap::new();
        let mut no_thash_samples: Vec<SpinRawHandSample> = Vec::new();
        let mut no_thash_uids: HashMap<u64, Vec<u64>> = HashMap::new();

        for s in all_samples {
            let bb_f = s.bb_units.max(1) as f64;
            if s.tournament_hash != 0 {
                let entry = by_thash
                    .entry((s.room_id, s.tournament_hash))
                    .or_insert_with(|| GameAcc {
                        hands: 0,
                        first_ts: s.timestamp_utc,
                        last_ts: s.timestamp_utc,
                        buyin_cents: s.buyin_cents,
                        buyin_currency: s.buyin_currency,
                        net_units: 0,
                        ev_units: 0,
                        net_bb: 0.0,
                        ev_bb: 0.0,
                        saw_hero_flag: false,
                        player_ids: Vec::new(),
                        sample_uids: Vec::new(),
                    });
                entry.hands += 1;
                entry.first_ts = entry.first_ts.min(s.timestamp_utc);
                entry.last_ts = entry.last_ts.max(s.timestamp_utc);
                if entry.buyin_cents <= 0 && s.buyin_cents > 0 {
                    entry.buyin_cents = s.buyin_cents;
                    entry.buyin_currency = s.buyin_currency;
                }
                entry.net_units += s.net_units as i128;
                entry.ev_units += s.ev_net_units as i128;
                entry.net_bb += (s.net_units as f64) / bb_f;
                entry.ev_bb += (s.ev_net_units as f64) / bb_f;
                entry.saw_hero_flag |= s.is_hero_flag;
                if entry.player_ids.len() < 8 && !entry.player_ids.contains(&s.player_id) {
                    entry.player_ids.push(s.player_id);
                }
                if entry.sample_uids.len() < 50
                    && !entry.sample_uids.last().is_some_and(|&u| u == s.hand_uid)
                {
                    entry.sample_uids.push(s.hand_uid);
                }
            } else {
                no_thash_uids.entry(s.hand_uid).or_default().push(s.hand_uid);
                no_thash_samples.push(s);
            }
        }

        for ((room_id, thash), g) in by_thash {
            let sum_opt = summaries_map.get(&(room_id, thash));
            let mut buyin_cents = g.buyin_cents;
            let mut buyin_cur_u8 = g.buyin_currency;
            if let Some(sr) = sum_opt {
                if buyin_cents <= 0 {
                    if let Some(bc) = sr.buyin_cents {
                        buyin_cents = bc as i32;
                        buyin_cur_u8 = sr.buyin_currency;
                    }
                } else if buyin_cur_u8 == Currency::Chips as u8
                    && sr.buyin_currency != Currency::Chips as u8
                {
                    buyin_cur_u8 = sr.buyin_currency;
                }
            }
            let cur = Currency::from_u8(buyin_cur_u8);
            let buyin_usd = (buyin_cents > 0)
                .then(|| spin_cents_to_usd(buyin_cents as u64, cur));

            let multiplier_x100 = sum_opt.and_then(|sr| {
                if let Some(m) = sr.multiplier_x100.filter(|&m| m > 0) {
                    Some(m)
                } else if let (Some(pool), true) = (sr.total_prize_pool_cents, buyin_cents > 0) {
                    let b = buyin_cents as u64;
                    Some(((pool.saturating_mul(100) + b / 2) / b).max(1) as u32)
                } else {
                    None
                }
            });

            let mut subject_is_summary_hero = |sr: &TournamentSummaryRecord| -> bool {
                if sr.hero_name.is_empty() || sr.hero_name.eq_ignore_ascii_case("Hero") {
                    return g.saw_hero_flag;
                }
                g.player_ids
                    .iter()
                    .any(|&pid| resolve_pname(pid).eq_ignore_ascii_case(&sr.hero_name))
            };

            let (hero_place, hero_prize_cents, hero_prize_usd) = if let Some(sr) = sum_opt {
                if sr.hero_place.is_some() && subject_is_summary_hero(sr) {
                    let prize_c = sr.hero_prize_cents.or_else(|| {
                        if sr.total_prize_pool_cents.is_some() {
                            Some(0)
                        } else {
                            None
                        }
                    });
                    let prize_u = prize_c.map(|c| spin_cents_to_usd(c, cur));
                    (sr.hero_place, prize_c, prize_u)
                } else {
                    (None, None, None)
                }
            } else {
                (None, None, None)
            };

            game_meta_rows.push(GameRowWithMeta {
                cur_u8: buyin_cur_u8,
                summary_matched: sum_opt.is_some(),
                row: SpinGameRow {
                    room: Room::from_u8(room_id).as_str().to_string(),
                    tournament_id: sum_opt
                        .map(|sr| sr.tournament_id.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("{thash:016x}")),
                    tournament_hash: thash.to_string(),
                    title: sum_opt.map(|sr| sr.title.clone()).unwrap_or_default(),
                    hands: g.hands,
                    first_timestamp_utc: g.first_ts,
                    last_timestamp_utc: g.last_ts,
                    buyin_cents,
                    currency_symbol: spin_currency_symbol(cur).to_string(),
                    buyin_usd,
                    multiplier_x100,
                    total_prize_pool_cents: sum_opt.and_then(|sr| sr.total_prize_pool_cents),
                    hero_place,
                    hero_prize_cents,
                    hero_prize_usd,
                    net_chips: (g.net_units as f64) / scale,
                    ev_chips: (g.ev_units as f64) / scale,
                    net_bb: g.net_bb,
                    ev_bb: g.ev_bb,
                    sample_hand_uids: g.sample_uids,
                },
            });
        }

        if !no_thash_samples.is_empty() {
            // Reconstruct legacy games lacking `tournament_hash` (e.g. 888 BLAST) via stack-graph chains
            let legacy_inputs: Vec<HandChainSample> = no_thash_samples
                .iter()
                .map(|s| HandChainSample {
                    timestamp_utc: s.timestamp_utc,
                    hand_uid: s.hand_uid,
                    room_hand_id_num: s.room_hand_id_num,
                    tournament_hash: 0,
                    n_players: s.n_players,
                    starting_stack: s.starting_stack,
                    net_units: s.net_units,
                    ev_net_units: s.ev_net_units,
                })
                .collect();
            let (legacy_chains, _) = reconstruct_spin_games(legacy_inputs, 600);
            let sample_by_uid: HashMap<u64, &SpinRawHandSample> = no_thash_samples
                .iter()
                .map(|s| (s.hand_uid, s))
                .collect();
            let _ = sample_by_uid;
            for ch in legacy_chains {
                let first_s = no_thash_samples
                    .iter()
                    .find(|s| s.timestamp_utc == ch.first_timestamp_utc);
                let room_id = first_s.map(|s| s.room_id).unwrap_or(0);
                let buyin_c = first_s.map(|s| s.buyin_cents).unwrap_or(0);
                let cur_u8 = first_s.map(|s| s.buyin_currency).unwrap_or(0);
                let cur = Currency::from_u8(cur_u8);
                let sample_uids: Vec<u64> = no_thash_samples
                    .iter()
                    .filter(|s| {
                        s.timestamp_utc >= ch.first_timestamp_utc
                            && s.timestamp_utc <= ch.last_timestamp_utc
                    })
                    .take(50)
                    .map(|s| s.hand_uid)
                    .collect();
                game_meta_rows.push(GameRowWithMeta {
                    cur_u8,
                    summary_matched: false,
                    row: SpinGameRow {
                        room: Room::from_u8(room_id).as_str().to_string(),
                        tournament_id: format!("chain-{}", ch.game_index),
                        tournament_hash: "0".to_string(),
                        title: String::new(),
                        hands: ch.hands,
                        first_timestamp_utc: ch.first_timestamp_utc,
                        last_timestamp_utc: ch.last_timestamp_utc,
                        buyin_cents: buyin_c,
                        currency_symbol: spin_currency_symbol(cur).to_string(),
                        buyin_usd: (buyin_c > 0).then(|| spin_cents_to_usd(buyin_c as u64, cur)),
                        multiplier_x100: None,
                        total_prize_pool_cents: None,
                        hero_place: None,
                        hero_prize_cents: None,
                        hero_prize_usd: None,
                        net_chips: ch.net_chips,
                        ev_chips: ch.ev_chips,
                        net_bb: 0.0,
                        ev_bb: 0.0,
                        sample_hand_uids: sample_uids,
                    },
                });
            }
        }
    }

    let tournaments_count = if is_pool_mode {
        pool_tournaments.len() as u64
    } else {
        game_meta_rows.len() as u64
    };
    let hands_per_game_mean = (tournaments_count > 0)
        .then(|| (total_hands as f64) / (tournaments_count as f64));

    let ev_vals: Vec<f64> = game_meta_rows.iter().map(|gm| gm.row.ev_chips).collect();
    let ev_stats = HonestSummary::from_slice(&ev_vals);

    let (cev_per_game, net_chips_per_game, ev_diff_per_game) =
        if !is_pool_mode && tournaments_count > 0 {
            let tg = tournaments_count as f64;
            let cev = total_ev_chips / tg;
            let net = total_net_chips / tg;
            (Some(cev), Some(net), Some(net - cev))
        } else {
            (None, None, None)
        };

    let (chips_per_100, ev_chips_per_100) = if !is_pool_mode && total_hands > 0 {
        let th = total_hands as f64;
        (
            Some((total_net_chips / th) * 100.0),
            Some((total_ev_chips / th) * 100.0),
        )
    } else {
        (None, None)
    };

    let make_phase = |hands: u64, net_u: i128, ev_u: i128, net_b: f64, ev_b: f64| -> SpinPhaseSplit {
        let nc = (net_u as f64) / scale;
        let ec = (ev_u as f64) / scale;
        let (c100, ec100, nb100, eb100) = if !is_pool_mode && hands > 0 {
            let hf = hands as f64;
            (
                Some((nc / hf) * 100.0),
                Some((ec / hf) * 100.0),
                Some((net_b / hf) * 100.0),
                Some((ev_b / hf) * 100.0),
            )
        } else {
            (None, None, None, None)
        };
        let cev_g = (!is_pool_mode && tournaments_count > 0 && hands > 0)
            .then(|| ec / (tournaments_count as f64));
        SpinPhaseSplit {
            hands,
            net_chips: nc,
            ev_chips: ec,
            chips_per_100: c100,
            ev_chips_per_100: ec100,
            net_bb_per_100: nb100,
            ev_bb_per_100: eb100,
            cev_per_game: cev_g,
        }
    };

    let five_six_way = make_phase(
        five_six_way_hands,
        five_six_way_net_units,
        five_six_way_ev_units,
        five_six_way_net_bb,
        five_six_way_ev_bb,
    );
    let four_way = make_phase(
        four_way_hands,
        four_way_net_units,
        four_way_ev_units,
        four_way_net_bb,
        four_way_ev_bb,
    );
    let three_way = make_phase(
        three_way_hands,
        three_way_net_units,
        three_way_ev_units,
        three_way_net_bb,
        three_way_ev_bb,
    );
    let hu = make_phase(
        hu_hands,
        hu_net_units,
        hu_ev_units,
        hu_net_bb,
        hu_ev_bb,
    );

    // Financial & Breakdown tables (`by_buyin`, `by_multiplier`)
    let mut summaries_matched = 0u64;
    let mut full_results_matched = 0u64;
    let mut itm_count = 0u64;
    let mut win_count = 0u64;
    let mut total_buyin_usd = 0.0f64;
    let mut total_won_usd = 0.0f64;

    #[derive(Default)]
    struct GroupAgg {
        tournaments: u64,
        hands: u64,
        net_chips: f64,
        ev_chips: f64,
        full_matched: u64,
        win_count: u64,
        buyin_usd_sum: f64,
        won_usd_sum: f64,
    }
    let mut buyin_map: HashMap<(u8, i32), GroupAgg> = HashMap::new();
    let mut mult_map: HashMap<(&'static str, &'static str, u8), GroupAgg> = HashMap::new();

    for gm in &game_meta_rows {
        let g = &gm.row;
        if gm.summary_matched {
            summaries_matched += 1;
        }
        let has_full = g.hero_place.is_some() && g.buyin_usd.is_some() && g.hero_prize_usd.is_some();
        let is_win = g.hero_place == Some(1);
        let is_itm = g.hero_prize_cents.is_some_and(|c| c > 0);
        if has_full {
            full_results_matched += 1;
            if is_win {
                win_count += 1;
            }
            if is_itm {
                itm_count += 1;
            }
            total_buyin_usd += g.buyin_usd.unwrap_or(0.0);
            total_won_usd += g.hero_prize_usd.unwrap_or(0.0);
        }

        let ba = buyin_map.entry((gm.cur_u8, g.buyin_cents)).or_default();
        ba.tournaments += 1;
        ba.hands += g.hands;
        ba.net_chips += g.net_chips;
        ba.ev_chips += g.ev_chips;
        if has_full {
            ba.full_matched += 1;
            if is_win {
                ba.win_count += 1;
            }
            ba.buyin_usd_sum += g.buyin_usd.unwrap_or(0.0);
            ba.won_usd_sum += g.hero_prize_usd.unwrap_or(0.0);
        }

        let mk = spin_multiplier_bucket(g.multiplier_x100);
        let ma = mult_map.entry(mk).or_default();
        ma.tournaments += 1;
        ma.hands += g.hands;
        ma.net_chips += g.net_chips;
        ma.ev_chips += g.ev_chips;
        if has_full {
            ma.full_matched += 1;
            if is_win {
                ma.win_count += 1;
            }
            ma.buyin_usd_sum += g.buyin_usd.unwrap_or(0.0);
            ma.won_usd_sum += g.hero_prize_usd.unwrap_or(0.0);
        }
    }

    let net_profit_usd = total_won_usd - total_buyin_usd;
    let financial = SpinFinancialSummary {
        summaries_matched,
        full_results_matched,
        itm_count,
        win_count,
        itm_pct: (full_results_matched > 0)
            .then(|| (itm_count as f64) * 100.0 / (full_results_matched as f64)),
        win_pct: (full_results_matched > 0)
            .then(|| (win_count as f64) * 100.0 / (full_results_matched as f64)),
        total_buyin_usd,
        total_won_usd,
        net_profit_usd,
        roi_pct: (full_results_matched > 0 && total_buyin_usd > 0.0)
            .then(|| (net_profit_usd / total_buyin_usd) * 100.0),
    };

    let mut by_buyin: Vec<SpinBuyinRow> = buyin_map
        .into_iter()
        .map(|((cur_u8, buyin_cents), agg)| {
            let cur = Currency::from_u8(cur_u8);
            SpinBuyinRow {
                label: spin_format_buyin_label(buyin_cents, cur),
                buyin_cents,
                buyin_currency: spin_currency_code(cur).to_string(),
                currency_symbol: spin_currency_symbol(cur).to_string(),
                tournaments: agg.tournaments,
                hands: agg.hands,
                cev_per_game: (agg.tournaments > 0)
                    .then(|| agg.ev_chips / (agg.tournaments as f64)),
                net_chips_per_game: (agg.tournaments > 0)
                    .then(|| agg.net_chips / (agg.tournaments as f64)),
                full_results_matched: agg.full_matched,
                roi_pct: (agg.full_matched > 0 && agg.buyin_usd_sum > 0.0)
                    .then(|| ((agg.won_usd_sum - agg.buyin_usd_sum) / agg.buyin_usd_sum) * 100.0),
            }
        })
        .collect();
    by_buyin.sort_by(|a, b| {
        b.buyin_cents
            .cmp(&a.buyin_cents)
            .then_with(|| b.tournaments.cmp(&a.tournaments))
    });

    let mut mult_items: Vec<(u8, SpinMultiplierRow)> = mult_map
        .into_iter()
        .map(|((key, label, ord), agg)| {
            (
                ord,
                SpinMultiplierRow {
                    key: key.to_string(),
                    label: label.to_string(),
                    tournaments: agg.tournaments,
                    share_pct: (tournaments_count > 0)
                        .then(|| (agg.tournaments as f64) * 100.0 / (tournaments_count as f64)),
                    hands: agg.hands,
                    cev_per_game: (agg.tournaments > 0)
                        .then(|| agg.ev_chips / (agg.tournaments as f64)),
                    net_chips_per_game: (agg.tournaments > 0)
                        .then(|| agg.net_chips / (agg.tournaments as f64)),
                    full_results_matched: agg.full_matched,
                    win_pct: (agg.full_matched > 0)
                        .then(|| (agg.win_count as f64) * 100.0 / (agg.full_matched as f64)),
                    roi_pct: (agg.full_matched > 0 && agg.buyin_usd_sum > 0.0).then(|| {
                        ((agg.won_usd_sum - agg.buyin_usd_sum) / agg.buyin_usd_sum) * 100.0
                    }),
                },
            )
        })
        .collect();
    mult_items.sort_by_key(|(ord, _)| *ord);
    let by_multiplier: Vec<SpinMultiplierRow> = mult_items.into_iter().map(|(_, r)| r).collect();

    let pos_rank = |t: &str, p: &str| -> (u8, u8) {
        let to = match t {
            "5-6max" => 0,
            "4max" => 1,
            "3max" => 2,
            _ => 3,
        };
        let po = match p {
            "MP" => 0,
            "LJ" => 1,
            "HJ" => 2,
            "CO" => 3,
            "BTN" => 4,
            "SB" => 5,
            "BB" => 6,
            _ => 7,
        };
        (to, po)
    };
    let br_rank = |b: &str| -> u8 {
        match b {
            "0-6" => 0,
            "6-10" => 1,
            "10-14" => 2,
            "14-18" => 3,
            _ => 4,
        }
    };
    let mut stack_brackets: Vec<SpinStackBracketRow> = brackets_agg
        .into_iter()
        .map(|((tbl, pos, br), (cnt, uids))| {
            let opps: u64 = cnt.iter().sum();
            let pct = |c: u64| (opps > 0).then(|| (c as f64) * 100.0 / (opps as f64));
            SpinStackBracketRow {
                table_state: tbl.to_string(),
                position: pos.to_string(),
                bracket: br.to_string(),
                opps,
                fold_pct: pct(cnt[0]),
                limp_pct: pct(cnt[1]),
                min_raise_pct: pct(cnt[2]),
                jam_pct: pct(cnt[3]),
                sample_hand_uids: uids,
            }
        })
        .collect();
    stack_brackets.sort_by(|a, b| {
        pos_rank(&a.table_state, &a.position)
            .cmp(&pos_rank(&b.table_state, &b.position))
            .then_with(|| br_rank(&a.bracket).cmp(&br_rank(&b.bracket)))
    });

    let mut game_rows: Vec<SpinGameRow> = game_meta_rows.into_iter().map(|gm| gm.row).collect();
    game_rows.sort_by(|a, b| {
        b.first_timestamp_utc
            .cmp(&a.first_timestamp_utc)
            .then_with(|| a.tournament_hash.cmp(&b.tournament_hash))
    });
    if max_games_listed > 0 && game_rows.len() > max_games_listed {
        game_rows.truncate(max_games_listed);
    } else if max_games_listed == 0 {
        game_rows.clear();
    }

    Ok(SpinAnalyticsReport {
        subject_label,
        is_pool_mode,
        eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
        tournaments_count,
        total_hands,
        hands_per_game_mean,
        total_net_chips,
        total_ev_chips,
        total_net_bb,
        total_ev_bb,
        cev_per_game,
        net_chips_per_game,
        ev_diff_per_game,
        chips_per_100,
        ev_chips_per_100,
        cev_std_dev: if !is_pool_mode { ev_stats.std_dev } else { None },
        cev_min: if !is_pool_mode { ev_stats.min } else { None },
        cev_max: if !is_pool_mode { ev_stats.max } else { None },
        five_six_way,
        four_way,
        three_way,
        hu,
        financial,
        by_buyin,
        by_multiplier,
        stack_brackets,
        games: game_rows,
    })
}

#[cfg(test)]
mod tests_v5078 {
    use super::*;

    fn mk_sample(ts: i64, hid: u64, th: u64, stack: i64, net: i64) -> HandChainSample {
        HandChainSample {
            hand_uid: hid,
            timestamp_utc: ts,
            room_hand_id_num: hid,
            tournament_hash: th,
            n_players: 3,
            starting_stack: stack,
            net_units: net,
            ev_net_units: net,
        }
    }

    #[test]
    fn v5078_k27_single_and_multi_hash_spin_survive_missing_hand() {
        // 1-hash profile with a lost middle hand (stack breaks 500 -> 800 != 500+100)
        let single_hash = vec![
            mk_sample(1_700_000_000, 1001, 0xAAAA_1111, 500_000, 100_000),
            mk_sample(1_700_000_060, 1003, 0xAAAA_1111, 800_000, -800_000),
        ];
        let (chains_one, _) = reconstruct_spin_games(single_hash, 600);
        assert_eq!(chains_one.len(), 1, "single-hash Spin with missing hand must reconstruct as 1 game");
        assert_eq!(chains_one[0].hands, 2);

        // 2-hash profile with missing hand inside second game
        let multi_hash = vec![
            mk_sample(1_700_000_000, 1001, 0xAAAA_1111, 500_000, -500_000),
            mk_sample(1_700_001_000, 2001, 0xBBBB_2222, 500_000, 50_000),
            mk_sample(1_700_001_060, 2003, 0xBBBB_2222, 700_000, -700_000),
        ];
        let (chains_two, _) = reconstruct_spin_games(multi_hash, 600);
        assert_eq!(chains_two.len(), 2, "two distinct Spin hashes with a missing hand must stay 2 games");
        assert_eq!(chains_two[1].hands, 2);
    }

    #[test]
    fn v5092_spin_five_six_way_and_dead_sb_spots() {
        assert_eq!(classify_spot(3, Position::Co), Some(("3max", "CO", "3max_CO")));
        assert_eq!(classify_spot(4, Position::Hj), Some(("4max", "HJ", "4max_HJ")));
        assert_eq!(classify_spot(5, Position::Lj), Some(("5-6max", "LJ", "5-6max_LJ")));
        assert_eq!(classify_spot(6, Position::Utg2), Some(("5-6max", "MP", "5-6max_MP")));

        let dir = std::env::temp_dir().join(format!(
            "pd_spin_v5092_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = UNIT_SCALE * 20;

        let mk_spin = |hid: &str, tid: &str, ts: i64, n_seats: u8| {
            let mut seats = Vec::with_capacity(n_seats as usize);
            for s in 1..=n_seats {
                seats.push(pd_model::RawSeat {
                    seat_no: s,
                    player_name: if s == 1 { "HeroSpin".into() } else { format!("V{s}") },
                    starting_stack: 25 * bb,
                    bounty: 0,
                    is_hero: s == 1,
                    is_sitting_out: false,
                    hole_cards: if s == 1 {
                        pd_model::HoleCards::parse_tokens("As Ks")
                    } else {
                        pd_model::HoleCards::EMPTY
                    },
                    showed_hand: false,
                    mucked_hand: false,
                });
            }
            let sb_seat = if n_seats == 2 { 1 } else { 2 };
            let bb_seat = if n_seats == 2 { 2 } else { 3 };
            let events = vec![
                pd_model::RawEvent::simple(sb_seat, Street::Preflop, ActionKind::PostSb, bb / 2),
                pd_model::RawEvent::simple(bb_seat, Street::Preflop, ActionKind::PostBb, bb),
                pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                pd_model::RawEvent::simple(sb_seat, Street::Preflop, ActionKind::Fold, 0),
                pd_model::RawEvent::simple(bb_seat, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                pd_model::RawEvent::simple(bb_seat, Street::Showdown, ActionKind::Collect, bb),
            ];
            let mut raw_ev_all = events;
            if n_seats > 3 {
                // Keep turn order valid for non-acting seats after BB before BTN folds? Actually BTN is seat 1 (first preflop on 3max, last after seats 4..N on 4/6max):
                // Place folds for seats 4..=n_seats BEFORE seat 1!
                raw_ev_all.clear();
                raw_ev_all.push(pd_model::RawEvent::simple(sb_seat, Street::Preflop, ActionKind::PostSb, bb / 2));
                raw_ev_all.push(pd_model::RawEvent::simple(bb_seat, Street::Preflop, ActionKind::PostBb, bb));
                for s in 4..=n_seats {
                    raw_ev_all.push(pd_model::RawEvent::simple(s, Street::Preflop, ActionKind::Fold, 0));
                }
                raw_ev_all.push(pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0));
                raw_ev_all.push(pd_model::RawEvent::simple(sb_seat, Street::Preflop, ActionKind::Fold, 0));
                raw_ev_all.push(pd_model::RawEvent::simple(bb_seat, Street::Preflop, ActionKind::UncalledReturn, bb / 2));
                raw_ev_all.push(pd_model::RawEvent::simple(bb_seat, Street::Showdown, ActionKind::Collect, bb));
            }
            let raw = pd_model::RawParsedHand {
                room: Room::GGPoker,
                room_hand_id: hid.to_string(),
                tournament_id: Some(tid.to_string()),
                table_name: "SG1".to_string(),
                game_type: pd_model::GameType::Nlh,
                format: GameFormat::BlastSpin,
                currency: Currency::Chips,
                table_max: n_seats,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 500,
                bounty_pool_cents: 0,
                buyin_currency: Currency::Usd,
                buyin_known: true,
                tournament_level: 1,
                rake_units: 0,
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: Some(bb + bb / 2),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats,
                events: raw_ev_all,
                boards: pd_model::BoardSet::EMPTY,
                raw_text: format!("Poker Hand #{hid}"),
            };
            pd_model::canonicalize_and_verify(raw, 1, 1).unwrap()
        };

        db.ingest_hands(
            "spin56.txt",
            vec![
                mk_spin("sp4", "9104", 1_750_000_100, 4),
                mk_spin("sp6", "9106", 1_750_000_200, 6),
            ],
            vec![],
        )
        .unwrap();
        let pid = db.resolve_player_id(Room::GGPoker, "HeroSpin").unwrap().unwrap();
        let rep = build_spin_analytics_report_cancellable(
            &db,
            &Subject::player(pid),
            "HeroSpin".to_string(),
            &QueryFilter::new(),
            50,
            &|| false,
        )
        .unwrap();
        assert_eq!(rep.four_way.hands, 1, "6-max must NOT leak into four_way");
        assert_eq!(rep.five_six_way.hands, 1, "6-max must land in five_six_way");
        assert!(
            rep.stack_brackets.iter().any(|b| b.table_state == "5-6max" && b.position == "BTN"),
            "6-max BTN must appear under 5-6max stack brackets"
        );
        assert!(
            rep.stack_brackets.iter().any(|b| b.table_state == "4max" && b.position == "BTN"),
            "4-max BTN must appear under 4max stack brackets"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws4_spin_blast_only_format_skip_and_multitable_chains() {
        let dir = std::env::temp_dir().join(format!(
            "pd_spin_ws4_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = UNIT_SCALE * 20;

        let mk_hand_fmt = |hid: &str, tid: &str, ts: i64, fmt: GameFormat| {
            let seats = vec![
                pd_model::RawSeat {
                    seat_no: 1,
                    player_name: "SpinHero".into(),
                    starting_stack: 20 * bb,
                    bounty: 0,
                    is_hero: true,
                    is_sitting_out: false,
                    hole_cards: pd_model::HoleCards::parse_tokens("As Ks"),
                    showed_hand: false,
                    mucked_hand: false,
                },
                pd_model::RawSeat {
                    seat_no: 2,
                    player_name: "V2".into(),
                    starting_stack: 20 * bb,
                    bounty: 0,
                    is_hero: false,
                    is_sitting_out: false,
                    hole_cards: pd_model::HoleCards::EMPTY,
                    showed_hand: false,
                    mucked_hand: false,
                },
                pd_model::RawSeat {
                    seat_no: 3,
                    player_name: "V3".into(),
                    starting_stack: 20 * bb,
                    bounty: 0,
                    is_hero: false,
                    is_sitting_out: false,
                    hole_cards: pd_model::HoleCards::EMPTY,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ];
            let events = vec![
                pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                pd_model::RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                pd_model::RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                pd_model::RawEvent::simple(3, Street::Showdown, ActionKind::Collect, bb),
            ];
            let raw = pd_model::RawParsedHand {
                room: Room::GGPoker,
                room_hand_id: hid.to_string(),
                tournament_id: Some(tid.to_string()),
                table_name: "T1".to_string(),
                game_type: pd_model::GameType::Nlh,
                format: fmt,
                currency: Currency::Chips,
                table_max: 3,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 500,
                bounty_pool_cents: 0,
                buyin_currency: Currency::Usd,
                buyin_known: true,
                tournament_level: 1,
                rake_units: 0,
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: Some(bb + bb / 2),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats,
                events,
                boards: pd_model::BoardSet::EMPTY,
                raw_text: format!("Hand #{hid}"),
            };
            pd_model::canonicalize_and_verify(raw, 1, 1).unwrap()
        };

        // Segment 1: pure MTT hands (must be skipped at segment header level when only_blast_spin_format = true)
        db.ingest_hands(
            "mtt_only.txt",
            (0..5)
                .map(|i| mk_hand_fmt(&format!("100{i}"), "5001", 1_750_000_000 + i * 30, GameFormat::Mtt))
                .collect(),
            vec![],
        )
        .unwrap();
        // Segment 2: 2 interleaved BlastSpin tournaments
        db.ingest_hands(
            "spin_only.txt",
            vec![
                mk_hand_fmt("2001", "8001", 1_750_010_000, GameFormat::BlastSpin),
                mk_hand_fmt("2002", "8002", 1_750_010_010, GameFormat::BlastSpin),
                mk_hand_fmt("2003", "8001", 1_750_010_020, GameFormat::BlastSpin),
                mk_hand_fmt("2004", "8002", 1_750_010_030, GameFormat::BlastSpin),
            ],
            vec![],
        )
        .unwrap();

        let pid = db.resolve_player_id(Room::GGPoker, "SpinHero").unwrap().unwrap();
        let spin_only = build_spin_blast_profile(
            &db,
            pid,
            &SpinBlastConfig {
                only_blast_spin_format: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(spin_only.total_hands, 4);
        assert_eq!(spin_only.games_reconstructed, 2);
        assert_eq!(spin_only.qualified_spots, 4);

        let all_fmt = build_spin_blast_profile(
            &db,
            pid,
            &SpinBlastConfig {
                only_blast_spin_format: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(all_fmt.total_hands, 9);
        assert_eq!(all_fmt.games_reconstructed, 3);
        assert_eq!(all_fmt.qualified_spots, 9);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws4_bughunt_reconstruct_spin_games_updates_min_open_ts_on_extend() {
        // Repro from audit #40 item #1:
        // Sample 0 has ts=0 (opens chain with min_open_ts still i64::MAX),
        // Sample 1 has ts=1000 (extends chain; MUST update min_open_ts to 1000),
        // Sample 2 has ts=1_000_000 (> 600s gap -> MUST close chain 1 and open chain 2).
        let samples = vec![
            mk_sample(0, 1001, 0, 500_000, 100_000),
            mk_sample(1_000, 1002, 0, 600_000, 0),
            mk_sample(1_000_000, 1003, 0, 600_000, 0),
        ];
        let (chains, _) = reconstruct_spin_games(samples, 600);
        assert_eq!(
            chains.len(),
            2,
            "extending a ts=0 chain to ts=1000 must still close it before ts=1_000_000"
        );
        assert_eq!(chains[0].hands, 2);
        assert_eq!(chains[1].hands, 1);
    }

    #[test]
    fn ws4_w25_reconstruct_spin_games_by_stack_parity() {
        // Interleaved multi-table Cash / legacy hands (`tournament_hash == 0`) with:
        // - exact stack matches (`diff == 0`) AND +/-1 rounding matches (`diff == 1`)
        // - busted chains (`expected_next_stack <= 0`)
        // - gap expiry (> 600s)
        // - tie-breaking by `last_ts` and `idx`
        let samples = vec![
            mk_sample(1_000, 101, 0, 500_000, 50_000),   // T1 -> exp 550_000
            mk_sample(1_005, 102, 0, 500_000, 50_000),   // T2 -> exp 550_000 (same exp, newer ts!)
            mk_sample(1_010, 103, 0, 550_000, -550_000), // matches T2 (newer last_ts), busts -> exp 0
            mk_sample(1_015, 104, 0, 550_001, 20_000),   // diff==1 matches T1 -> exp 570_001
            mk_sample(1_020, 105, 0, 570_001, -10_001),  // matches T1 -> exp 560_000
            mk_sample(2_000, 106, 0, 560_000, 10_000),   // > 600s gap -> closes T1, starts T3 -> exp 570_000
            mk_sample(2_005, 107, 0, 570_000, 30_000),   // matches T3 -> exp 600_000
        ];

        // Reference naive O(N^2) scan without `by_stack` index for exact parity check.
        fn naive_reconstruct(
            mut samples: Vec<HandChainSample>,
            max_gap: i64,
        ) -> Vec<SpinBlastGameChain> {
            samples.sort_unstable_by_key(|s| (s.timestamp_utc, s.room_hand_id_num, s.hand_uid));
            let mut open: Vec<OpenGameChain> = Vec::new();
            let mut finished: Vec<OpenGameChain> = Vec::new();
            for s in samples {
                let mut i = 0;
                while i < open.len() {
                    let gap_ok = s.timestamp_utc == 0
                        || open[i].last_ts == 0
                        || s.timestamp_utc.saturating_sub(open[i].last_ts) <= max_gap;
                    if !gap_ok || open[i].expected_next_stack <= 0 {
                        finished.push(open.swap_remove(i));
                    } else {
                        i += 1;
                    }
                }
                let mut best: Option<(usize, (i64, i64))> = None;
                for (idx, ch) in open.iter().enumerate() {
                    if s.n_players > ch.last_n_players
                        || s.starting_stack <= 0
                        || ch.expected_next_stack <= 0
                    {
                        continue;
                    }
                    let diff = (s.starting_stack - ch.expected_next_stack).abs();
                    if diff > 1 {
                        continue;
                    }
                    if s.room_hand_id_num != 0
                        && ch.last_hid != 0
                        && s.room_hand_id_num <= ch.last_hid
                    {
                        continue;
                    }
                    let key = (diff.min(1) + 10, ch.last_ts);
                    let better = match best {
                        None => true,
                        Some((bi, bs)) => {
                            key.0 < bs.0
                                || (key.0 == bs.0
                                    && (key.1 > bs.1 || (key.1 == bs.1 && idx < bi)))
                        }
                    };
                    if better {
                        best = Some((idx, key));
                    }
                }
                if let Some((idx, _)) = best {
                    let ch = &mut open[idx];
                    ch.hands += 1;
                    ch.last_ts = s.timestamp_utc;
                    if ch.first_hid == 0 && s.room_hand_id_num > 0 {
                        ch.first_hid = s.room_hand_id_num;
                    }
                    if s.room_hand_id_num > 0 {
                        ch.last_hid = s.room_hand_id_num;
                        ch.has_room_id = true;
                    }
                    ch.last_n_players = s.n_players;
                    ch.expected_next_stack = s.starting_stack.saturating_add(s.net_units);
                    ch.net_units_sum += s.net_units as i128;
                    ch.ev_units_sum += s.ev_net_units as i128;
                } else {
                    open.push(OpenGameChain {
                        t_hash: s.tournament_hash,
                        hands: 1,
                        first_ts: s.timestamp_utc,
                        last_ts: s.timestamp_utc,
                        first_hid: s.room_hand_id_num,
                        last_hid: s.room_hand_id_num,
                        has_room_id: s.room_hand_id_num > 0,
                        has_nonconst_thash: false,
                        last_n_players: s.n_players,
                        expected_next_stack: s.starting_stack.saturating_add(s.net_units),
                        net_units_sum: s.net_units as i128,
                        ev_units_sum: s.ev_net_units as i128,
                    });
                }
            }
            finished.extend(open);
            finished.sort_by_key(|c| (c.first_ts, c.first_hid, c.t_hash));
            finished
                .into_iter()
                .enumerate()
                .map(|(i, c)| c.into_report(i + 1))
                .collect()
        }

        let expected = naive_reconstruct(samples.clone(), 600);
        let (got, method) = reconstruct_spin_games(samples, 600);
        assert_eq!(method, "room_hand_id");
        assert_eq!(got, expected);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].hands, 3); // T1: 101, 104, 105
        assert_eq!(got[1].hands, 2); // T2: 102, 103 (busted)
        assert_eq!(got[2].hands, 2); // T3: 106, 107
    }

    #[test]
    fn ws4_w4_spin_blast_lean_and_full_sidecar_exact_parity() {
        let dir = std::env::temp_dir().join(format!(
            "pd_af_w4_spin_sidecar_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut db = Database::open_or_create(&dir).unwrap();

        let mk_stack_hand = |hid: &str, ts: i64, hero_stack_bb: i64, opp_stack_bb: i64, jam: bool| {
            let bb = 10_000i64;
            let h_stack = hero_stack_bb * bb;
            let o_stack = opp_stack_bb * bb;
            let mut events = vec![
                pd_model::RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            ];
            if jam {
                let eff = h_stack.min(o_stack);
                events.push(pd_model::RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: h_stack,
                    is_raise_to: true,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
                events.push(pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0));
                events.push(pd_model::RawEvent::simple(
                    1,
                    Street::Preflop,
                    ActionKind::UncalledReturn,
                    h_stack - bb,
                ));
                events.push(pd_model::RawEvent::simple(
                    1,
                    Street::Showdown,
                    ActionKind::Collect,
                    2 * bb,
                ));
                let _ = eff;
            } else {
                events.push(pd_model::RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: 2 * bb,
                    is_raise_to: true,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
                events.push(pd_model::RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0));
                events.push(pd_model::RawEvent::simple(
                    1,
                    Street::Preflop,
                    ActionKind::UncalledReturn,
                    bb,
                ));
                events.push(pd_model::RawEvent::simple(
                    1,
                    Street::Showdown,
                    ActionKind::Collect,
                    2 * bb,
                ));
            }
            let raw = pd_model::RawParsedHand {
                room: Room::GGPoker,
                room_hand_id: hid.to_string(),
                tournament_id: Some("9001".to_string()),
                table_name: "T_W4".to_string(),
                game_type: pd_model::GameType::Nlh,
                format: GameFormat::BlastSpin,
                currency: Currency::Chips,
                table_max: 3,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 500,
                bounty_pool_cents: 0,
                buyin_currency: Currency::Usd,
                buyin_known: true,
                tournament_level: 1,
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
                seats: vec![
                    pd_model::RawSeat {
                        seat_no: 1,
                        player_name: "HeroSpinW4".to_string(),
                        starting_stack: h_stack,
                        bounty: 0,
                        hole_cards: pd_model::HoleCards::from_slice(&[
                            Card::parse("As").unwrap(),
                            Card::parse("Kd").unwrap(),
                        ]),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    pd_model::RawSeat {
                        seat_no: 2,
                        player_name: "OppSpinW4".to_string(),
                        starting_stack: o_stack,
                        bounty: 0,
                        hole_cards: pd_model::HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events,
                boards: pd_model::BoardSet::EMPTY,
                raw_text: format!("Hand #{hid}"),
            };
            pd_model::canonicalize_and_verify(raw, 1, 1).unwrap()
        };

        // Mix of deep 100bb hands (skipped on Lean via exact upper-bound!), hero-100bb-vs-short-12bb
        // (MUST NOT be skipped!), and short 8bb jams + 15bb min-raises.
        let mut hands = Vec::new();
        for i in 0..6i64 {
            hands.push(mk_stack_hand(&format!("d{i}"), 1_760_000_000 + i * 20, 100, 100, false));
            hands.push(mk_stack_hand(&format!("s{i}"), 1_760_000_500 + i * 20, 100, 12, false));
            hands.push(mk_stack_hand(&format!("j{i}"), 1_760_001_000 + i * 20, 8, 20, true));
            hands.push(mk_stack_hand(&format!("m{i}"), 1_760_001_500 + i * 20, 15, 18, false));
        }
        db.ingest_hands("w4_spin.txt", hands, vec![]).unwrap();

        let pid = db
            .resolve_player_id(Room::GGPoker, "HeroSpinW4")
            .unwrap()
            .unwrap();
        let cfg = SpinBlastConfig {
            min_stack_bb: 1,
            max_stack_bb: 25,
            min_cell_n: 1,
            only_blast_spin_format: false,
            ..Default::default()
        };

        let prof_cold = build_spin_blast_profile(&db, pid, &cfg).unwrap();
        let an_cold = build_spin_analytics_report_cancellable(
            &db,
            &Subject::player(pid),
            "HeroSpinW4".into(),
            &QueryFilter::new(),
            50,
            &|| false,
        )
        .unwrap();

        // Lean sidecars (decisions_hot + decisions_ev + decisions_lines)
        pd_stats::ensure_decisions_sidecars(&db).unwrap();
        let prof_lean = build_spin_blast_profile(&db, pid, &cfg).unwrap();
        let an_lean = build_spin_analytics_report_cancellable(
            &db,
            &Subject::player(pid),
            "HeroSpinW4".into(),
            &QueryFilter::new(),
            50,
            &|| false,
        )
        .unwrap();
        assert_eq!(prof_lean, prof_cold);
        assert_eq!(an_lean.stack_brackets, an_cold.stack_brackets);
        assert_eq!(an_lean.games, an_cold.games);

        // Full sidecars (+ decisions_num.bin -> 0 events.zst!)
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
        let prof_full = build_spin_blast_profile(&db, pid, &cfg).unwrap();
        let an_full = build_spin_analytics_report_cancellable(
            &db,
            &Subject::player(pid),
            "HeroSpinW4".into(),
            &QueryFilter::new(),
            50,
            &|| false,
        )
        .unwrap();
        assert_eq!(prof_full, prof_cold);
        assert_eq!(an_full.stack_brackets, an_cold.stack_brackets);
        assert_eq!(an_full.games, an_cold.games);
        // Must count the 18 qualified hands (6x 12bb + 6x 8bb + 6x 15bb), excluding the 6x 100bb hands!
        assert_eq!(prof_full.qualified_spots, 18);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
