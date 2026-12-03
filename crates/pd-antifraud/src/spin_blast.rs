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

use crate::error::{AntiFraudError, Result};
use crate::stats_math::{antifraud_pool, HonestSummary};
use pd_model::{
    ev_flags, ActionKind, Card, EventV2Rec, GameFormat, Position, Room, Street, UNIT_SCALE,
};
use pd_stats::{QueryFilter, Subject};
use pd_storage::{Database, SegmentReader};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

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
    total_hands: u64,
    spot_counts: HashMap<(&'static str, &'static str, &'static str, u32), [u64; 4]>,
    combo_counts: HashMap<(&'static str, u32, u8), [u64; 4]>,
    chain_samples: Vec<HandChainSample>,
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
            Position::Btn => Some(("3max", "BTN", "3max_BTN")),
            Position::Sb => Some(("3max", "SB", "3max_SB")),
            Position::Bb => Some(("3max", "BB", "3max_BB")),
            _ => None,
        },
        _ => None,
    }
}

#[inline]
fn first_preflop_decision_bucket(
    events: &[EventV2Rec],
    hero_seat: u8,
    bb: i64,
) -> Option<(u32, usize)> {
    let mut pre_raises = 0u8;
    for ev in events {
        if Street::from_u8(ev.street) != Street::Preflop {
            continue;
        }
        let act = ActionKind::from_u8(ev.action);
        if !act.is_decision() {
            continue;
        }
        if ev.actor_seat == hero_seat {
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
                let _ = pre_raises;
                1
            } else {
                return None;
            };
            return Some((bb_round as u32, bucket));
        }
        match act {
            ActionKind::Raise | ActionKind::Bet => pre_raises = pre_raises.saturating_add(1),
            ActionKind::AllIn if ev.total_street_bet > bb => {
                pre_raises = pre_raises.saturating_add(1);
            }
            _ => {}
        }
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
    samples.sort_unstable_by_key(|s| (s.timestamp_utc, s.room_hand_id_num, s.hand_uid));

    let distinct_thashes: HashSet<u64> = samples
        .iter()
        .map(|s| s.tournament_hash)
        .filter(|&h| h != 0)
        .collect();
    let thash_is_informative = distinct_thashes.len() > 1;

    let mut open: Vec<OpenGameChain> = Vec::new();
    let mut finished: Vec<OpenGameChain> = Vec::new();

    let close_stale = |cur_ts: i64, open: &mut Vec<OpenGameChain>, finished: &mut Vec<OpenGameChain>| {
        let mut i = 0usize;
        while i < open.len() {
            let gap_ok = cur_ts == 0
                || open[i].last_ts == 0
                || cur_ts.saturating_sub(open[i].last_ts) <= max_game_gap_secs;
            if !gap_ok || open[i].expected_next_stack <= 0 {
                let done = open.swap_remove(i);
                finished.push(done);
            } else {
                i += 1;
            }
        }
    };

    for s in samples {
        close_stale(s.timestamp_utc, &mut open, &mut finished);

        let mut best_idx: Option<usize> = None;
        let mut best_score: (i64, i64) = (i64::MAX, i64::MIN);
        for (idx, ch) in open.iter().enumerate() {
            if thash_is_informative
                && s.tournament_hash != 0
                && ch.t_hash != 0
                && s.tournament_hash != ch.t_hash
            {
                continue;
            }
            if s.n_players > ch.last_n_players {
                continue;
            }
            if s.starting_stack <= 0 || ch.expected_next_stack <= 0 {
                continue;
            }
            let diff = (s.starting_stack - ch.expected_next_stack).abs();
            if diff > 1 {
                continue;
            }
            let hid_ok = s.room_hand_id_num == 0
                || ch.last_hid == 0
                || s.room_hand_id_num > ch.last_hid;
            if !hid_ok {
                continue;
            }
            let same_th = if s.tournament_hash != 0 && s.tournament_hash == ch.t_hash {
                0
            } else {
                1
            };
            let key = (diff + same_th * 10, ch.last_ts);
            if best_idx.is_none() || key.0 < best_score.0 || (key.0 == best_score.0 && key.1 > best_score.1) {
                best_idx = Some(idx);
                best_score = key;
            }
        }

        if let Some(idx) = best_idx {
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
            if ch.t_hash == 0 && s.tournament_hash != 0 {
                ch.t_hash = s.tournament_hash;
            }
            ch.has_nonconst_thash |= thash_is_informative && s.tournament_hash != 0;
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
                has_nonconst_thash: thash_is_informative && s.tournament_hash != 0,
                last_n_players: s.n_players,
                expected_next_stack: s.starting_stack.saturating_add(s.net_units),
                net_units_sum: s.net_units as i128,
                ev_units_sum: s.ev_net_units as i128,
            });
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

    let compiled = cfg.query.compile(&Subject::player(player_id));
    let overlays = db.card_overlay_view();
    let has_overlays = db.has_overlays();

    let candidate_segs: Vec<&SegmentReader> = db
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

    let partials: Vec<SpinBlastSegAcc> = antifraud_pool().install(|| {
        candidate_segs
            .par_iter()
            .map(|seg| -> Result<SpinBlastSegAcc> {
                if is_cancelled() {
                    return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                }
                let mut acc = SpinBlastSegAcc::default();
                let mut recs = seg.read_player_hands_ephemeral(player_id)?;
                if recs.is_empty() {
                    return Ok(acc);
                }
                recs.sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
                let hands = seg.hands();
                let is_v2 = seg.is_v2();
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
                    if !(hand.n_players == 2 || hand.n_players == 3) {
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

                    acc.total_hands += 1;
                    acc.chain_samples.push(HandChainSample {
                        timestamp_utc: hand.timestamp_utc,
                        hand_uid: hand.hand_uid,
                        room_hand_id_num: seg.room_hand_id_u64(rec.hand_local_idx),
                        tournament_hash: seg.tournament_hash(rec.hand_local_idx),
                        n_players: hand.n_players,
                        starting_stack: rec.starting_stack,
                        net_units: rec.net_units,
                        ev_net_units: rec.ev_net_units,
                    });

                    let Some((tbl, pos_str, grp)) =
                        classify_spot(hand.n_players, Position::from_u8(rec.position))
                    else {
                        continue;
                    };

                    let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                        &[]
                    } else if !is_v2 {
                        seg.hand_events(hand)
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

                    let Some((stack_bb, act_bucket)) =
                        first_preflop_decision_bucket(ev_slice, rec.seat_idx, hand.bb_units.max(1))
                    else {
                        continue;
                    };
                    if stack_bb < lo_bb || stack_bb > hi_bb {
                        continue;
                    }

                    let slot = acc
                        .spot_counts
                        .entry((tbl, pos_str, grp, stack_bb))
                        .or_insert([0; 4]);
                    slot[act_bucket] += 1;

                    if rec.hole_len == 2 {
                        if let Some(c169) =
                            Card::matrix_169_index(Card(rec.hole_cards[0]), Card(rec.hole_cards[1]))
                        {
                            let c_slot =
                                acc.combo_counts.entry((grp, stack_bb, c169)).or_insert([0; 4]);
                            c_slot[act_bucket] += 1;
                        }
                    }
                }
                Ok(acc)
            })
            .collect::<Result<Vec<_>>>()
    })?;

    let mut total_hands = 0u64;
    let mut spot_counts: HashMap<(&'static str, &'static str, &'static str, u32), [u64; 4]> =
        HashMap::new();
    let mut combo_counts: HashMap<(&'static str, u32, u8), [u64; 4]> = HashMap::new();
    let mut chain_samples: Vec<HandChainSample> = Vec::new();

    for p in partials {
        total_hands += p.total_hands;
        for (k, v) in p.spot_counts {
            let d = spot_counts.entry(k).or_insert([0; 4]);
            for i in 0..4 {
                d[i] += v[i];
            }
        }
        for (k, v) in p.combo_counts {
            let d = combo_counts.entry(k).or_insert([0; 4]);
            for i in 0..4 {
                d[i] += v[i];
            }
        }
        chain_samples.extend(p.chain_samples);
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
