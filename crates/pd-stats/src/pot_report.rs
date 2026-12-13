#[path = "pot_meta_sidecar.rs"]
mod pot_meta_sidecar;

use crate::error::Result;
use crate::query::{canonical_hero_position, AllInMode, QueryFilter, Subject, ALL_TOURNEY_FORMAT_MASK};
use crate::vm::{
    db_has_live_overlays, load_tombstoned_set, stats_pool, EventSuperchunkCursor,
    POOL_EVENT_SUPERCHUNK_BLOCKS,
};
use pd_model::{
    ev_flags, hand_flags, pf_flags, ActionKind, Card, Currency, EventV2Rec, GameFormat, HandRec,
    PlayerHandRec, Position, Room, Units,
};
use pd_storage::{Database, SegmentReader};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::time::Instant;

/// Prebuild or verify `seg_XXXXXX/pot_meta.bin` sidecars across all live segments of a writable DB
/// in parallel so subsequent Pot Reports skip `events.zst` decompression completely.
/// Cleanly returns `0` without writing on read-only DBs.
pub fn ensure_pot_meta_sidecars(db: &Database) -> usize {
    if db.is_read_only() {
        return 0;
    }
    let segs: Vec<&SegmentReader> = db
        .segments()
        .iter()
        .filter(|s| s.header().n_hands > 0 && pot_meta_sidecar::load_pot_meta(s).is_none())
        .collect();
    if segs.is_empty() {
        return 0;
    }
    stats_pool().install(|| {
        segs.par_iter()
            .filter(|seg| {
                pot_meta_sidecar::build_pot_meta_in_memory(seg, None)
                    .is_some_and(|m| pot_meta_sidecar::write_pot_meta_atomic(seg, &m))
            })
            .count()
    })
}

/// Read all `PlayerHandRec` records of `seg` sequentially using 64-block bulk OS reads
/// without nested rayon thread-pool contention.
fn read_all_player_hands_bulk_into(
    seg: &SegmentReader,
    cancel: Option<&AtomicBool>,
    blk_buf: &mut Vec<PlayerHandRec>,
    raw_buf: &mut Vec<u8>,
    out: &mut Vec<PlayerHandRec>,
) -> Result<usize> {
    out.clear();
    let expected = seg.header().n_player_hands as usize;
    if out.capacity() < expected {
        out.reserve(expected - out.capacity());
    }
    seg.for_each_player_block_bulk_cancellable(cancel, blk_buf, raw_buf, |blk| {
        out.extend_from_slice(blk);
    })?;
    Ok(out.len())
}

fn default_true() -> bool {
    true
}

fn default_stack_edges_bb() -> Vec<f64> {
    vec![15.0, 30.0, 50.0, 80.0, 120.0]
}

fn default_pot_edges_bb() -> Vec<f64> {
    vec![10.0, 25.0, 50.0, 100.0]
}

fn default_top_hands_limit() -> usize {
    50
}

fn default_bucket_sample_hands() -> usize {
    40
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriFilter {
    #[default]
    Any,
    Only,
    Exclude,
}

impl TriFilter {
    #[inline]
    pub fn matches(self, flag: bool) -> bool {
        match self {
            Self::Any => true,
            Self::Only => flag,
            Self::Exclude => !flag,
        }
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlopPlayersFilter {
    #[default]
    Any,
    Hu,
    ThreeWay,
    Multiway,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PotReportStackBasis {
    #[default]
    Effective,
    Own,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PotTypeFilter {
    Unopened,
    Limped,
    Srp,
    ThreeBet,
    FourBetPlus,
    Bvb,
}

impl PotTypeFilter {
    pub const fn key(self) -> &'static str {
        match self {
            Self::Unopened => "unopened",
            Self::Limped => "limped",
            Self::Srp => "srp",
            Self::ThreeBet => "three_bet",
            Self::FourBetPlus => "four_bet_plus",
            Self::Bvb => "bvb",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Unopened => "Unopened / Walk",
            Self::Limped => "Limped Pot",
            Self::Srp => "SRP (1 Raise)",
            Self::ThreeBet => "3-Bet Pot",
            Self::FourBetPlus => "4-Bet+ Pot",
            Self::Bvb => "BvB (SB vs BB)",
        }
    }
}

/// Canonical quick-filter tags evaluated per hero hand.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum StasFilterTag {
    /// `!allin_pf && saw_flop && |net_bb| in [2, 13]`
    #[serde(
        rename = "net_2_13",
        alias = "inv_2_13",
        alias = "inv2_to13",
        alias = "inv_2_to_13",
        alias = "net2_to13",
        alias = "net_2_to_13"
    )]
    Net2To13,
    /// `!allin_pf && saw_flop && |net_bb| in [13, 30]`
    #[serde(
        rename = "net_13_30",
        alias = "inv_13_24",
        alias = "inv_13_to_24",
        alias = "inv13_to24",
        alias = "net_13_to_30",
        alias = "net13_to30"
    )]
    Net13To30,
    /// `!allin_pf && |net_bb| > 30` (without `saw_flop` requirement)
    #[serde(
        rename = "net_gt_30",
        alias = "inv_gt_30",
        alias = "inv_gt30",
        alias = "net_gt30"
    )]
    NetGt30,
    /// `!allin_pf && saw_flop && players_on_flop == 3`
    #[serde(rename = "way3_flop", alias = "way3")]
    Way3Flop,
    /// Canonical preflop all-in runout
    #[serde(rename = "allin_pf", alias = "allinpf")]
    AllinPf,
    /// Tournament bust (`is_tourney && starting_stack + net_units <= 100`)
    #[serde(rename = "bust")]
    Bust,
}

impl StasFilterTag {
    pub const ALL: [Self; 6] = [
        Self::Net2To13,
        Self::Net13To30,
        Self::NetGt30,
        Self::Way3Flop,
        Self::AllinPf,
        Self::Bust,
    ];

    pub const fn bit(self) -> u8 {
        match self {
            Self::Net2To13 => 1 << 0,
            Self::Net13To30 => 1 << 1,
            Self::NetGt30 => 1 << 2,
            Self::Way3Flop => 1 << 3,
            Self::AllinPf => 1 << 4,
            Self::Bust => 1 << 5,
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Net2To13 => "net_2_13",
            Self::Net13To30 => "net_13_30",
            Self::NetGt30 => "net_gt_30",
            Self::Way3Flop => "way3_flop",
            Self::AllinPf => "allin_pf",
            Self::Bust => "bust",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Net2To13 => "Выиграл/проиграл 2–13 bb (флоп)",
            Self::Net13To30 => "Выиграл/проиграл 13–30 bb (флоп)",
            Self::NetGt30 => "Выиграл/проиграл > 30 bb",
            Self::Way3Flop => "3-way на флопе",
            Self::AllinPf => "Олл-ин префлоп",
            Self::Bust => "Вылет (MTT)",
        }
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetThresholdScope {
    /// Whole-hand net result in bb (`player.net_units / bb`), classic HM2 style.
    #[default]
    WholeHand,
    /// Net profit strictly from the flop onward (`(net_units + preflop_invested) / bb`, `ev_from_node`).
    Postflop,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandStrengthStreet {
    /// Last postflop street reached by the hero (`River` -> `Turn` -> `Flop`).
    #[default]
    Last,
    Flop,
    Turn,
    River,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PotReportSections {
    #[serde(default = "default_true")]
    pub summary: bool,
    #[serde(default = "default_true")]
    pub by_position: bool,
    #[serde(default = "default_true")]
    pub by_stack: bool,
    #[serde(default = "default_true")]
    pub by_pot_size: bool,
    #[serde(default = "default_true")]
    pub by_pot_type: bool,
    #[serde(default = "default_true")]
    pub by_stas_filters: bool,
    #[serde(default = "default_true")]
    pub by_hand_strength: bool,
    #[serde(default = "default_true")]
    pub by_br_stage: bool,
    #[serde(default = "default_true")]
    pub top_hands: bool,
}

impl Default for PotReportSections {
    fn default() -> Self {
        Self {
            summary: true,
            by_position: true,
            by_stack: true,
            by_pot_size: true,
            by_pot_type: true,
            by_stas_filters: true,
            by_hand_strength: true,
            by_br_stage: true,
            top_hands: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PotReportSpec {
    #[serde(default)]
    pub filter: QueryFilter,
    #[serde(default)]
    pub stack_basis: PotReportStackBasis,
    #[serde(default)]
    pub min_stack_bb: Option<f64>,
    #[serde(default)]
    pub max_stack_bb: Option<f64>,
    #[serde(default)]
    pub min_stage_x: Option<f64>,
    #[serde(default)]
    pub max_stage_x: Option<f64>,
    #[serde(default = "default_stack_edges_bb")]
    pub stack_edges_bb: Vec<f64>,
    #[serde(default)]
    pub min_pot_bb: Option<f64>,
    #[serde(default)]
    pub max_pot_bb: Option<f64>,
    #[serde(default = "default_pot_edges_bb")]
    pub pot_edges_bb: Vec<f64>,
    #[serde(default)]
    pub net_scope: NetThresholdScope,
    #[serde(default)]
    pub min_won_bb: Option<f64>,
    /// Positive number in bb: e.g. `20.0` matches hands with `net <= -20.0 bb`.
    #[serde(default)]
    pub min_lost_bb: Option<f64>,
    /// Positive number in bb: matches hands with `|net| >= X bb` (won OR lost >= X bb).
    #[serde(default)]
    pub min_abs_net_bb: Option<f64>,
    #[serde(default)]
    pub min_invested_bb: Option<f64>,
    #[serde(default)]
    pub max_invested_bb: Option<f64>,
    #[serde(default)]
    pub pot_types: Vec<PotTypeFilter>,
    #[serde(default)]
    pub flop_players: FlopPlayersFilter,
    #[serde(default)]
    pub allin_preflop: TriFilter,
    #[serde(default)]
    pub saw_flop: TriFilter,
    #[serde(default)]
    pub went_to_sd: TriFilter,
    #[serde(default)]
    pub vpip_only: bool,
    #[serde(default)]
    pub busted_only: bool,
    #[serde(default)]
    pub stas_tags: Vec<StasFilterTag>,
    #[serde(default)]
    pub hand_strength_street: HandStrengthStreet,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spot_stat_spec: Option<crate::custom_spec::PlainBuilderSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spot_stat_match: Option<String>,
    #[serde(default)]
    pub sections: PotReportSections,
    #[serde(default = "default_top_hands_limit")]
    pub top_hands_limit: usize,
    #[serde(default = "default_bucket_sample_hands")]
    pub max_bucket_sample_hands: usize,
}

impl Default for PotReportSpec {
    fn default() -> Self {
        Self {
            filter: QueryFilter::default(),
            stack_basis: PotReportStackBasis::Effective,
            min_stack_bb: None,
            max_stack_bb: None,
            min_stage_x: None,
            max_stage_x: None,
            stack_edges_bb: default_stack_edges_bb(),
            min_pot_bb: None,
            max_pot_bb: None,
            pot_edges_bb: default_pot_edges_bb(),
            net_scope: NetThresholdScope::WholeHand,
            min_won_bb: None,
            min_lost_bb: None,
            min_abs_net_bb: None,
            min_invested_bb: None,
            max_invested_bb: None,
            pot_types: Vec::new(),
            flop_players: FlopPlayersFilter::Any,
            allin_preflop: TriFilter::Any,
            saw_flop: TriFilter::Any,
            went_to_sd: TriFilter::Any,
            vpip_only: false,
            busted_only: false,
            stas_tags: Vec::new(),
            hand_strength_street: HandStrengthStreet::Last,
            spot_stat_spec: None,
            spot_stat_match: None,
            sections: PotReportSections::default(),
            top_hands_limit: default_top_hands_limit(),
            max_bucket_sample_hands: default_bucket_sample_hands(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PotBucketRow {
    pub key: String,
    pub label: String,
    pub hands: u64,
    pub net_bb: f64,
    pub bb_per_100: Option<f64>,
    pub ev_bb: f64,
    pub ev_bb_per_100: Option<f64>,
    pub sd_bb: f64,
    pub nsd_bb: f64,
    #[serde(default)]
    pub sd_bb_per_100: Option<f64>,
    #[serde(default)]
    pub nsd_bb_per_100: Option<f64>,
    #[serde(default)]
    pub is_cash: bool,
    #[serde(default)]
    pub net_money: Option<f64>,
    #[serde(default)]
    pub currency: Option<String>,
    pub mean_pot_bb: Option<f64>,
    pub max_pot_bb: Option<f64>,
    pub mean_invested_bb: Option<f64>,
    pub won_hands: u64,
    pub lost_hands: u64,
    pub win_pct: Option<f64>,
    pub vpip_pct: Option<f64>,
    pub pfr_pct: Option<f64>,
    pub saw_flop_pct: Option<f64>,
    pub wtsd_pct: Option<f64>,
    pub wwsf_pct: Option<f64>,
    pub min_net_bb: Option<f64>,
    pub max_net_bb: Option<f64>,
    pub std_dev_bb: Option<f64>,
    pub sample_hand_uids: Vec<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PotTopHand {
    pub hand_uid: u64,
    #[serde(default)]
    pub player_id: u64,
    #[serde(default)]
    pub seat_idx: u8,
    pub timestamp_utc: i64,
    pub position: String,
    pub hole_cards: Vec<String>,
    pub board: Vec<String>,
    pub pot_bb: f64,
    pub net_bb: f64,
    pub ev_bb: f64,
    pub postflop_net_bb: f64,
    pub invested_bb: f64,
    pub stack_bb: f64,
    pub pot_type: String,
    pub players_on_flop: u8,
    pub allin_preflop: bool,
    pub went_to_sd: bool,
    pub busted: bool,
    pub bb_units: i64,
    #[serde(default)]
    pub sb_units: i64,
    #[serde(default)]
    pub ante_units: i64,
    #[serde(default)]
    pub net_units: i64,
    #[serde(default)]
    pub pot_units: i64,
    #[serde(default)]
    pub currency: String,
    #[serde(default)]
    pub buyin_cents: i32,
    #[serde(default)]
    pub buyin_usd_cents: i32,
    #[serde(default)]
    pub buyin_currency: String,
    #[serde(default)]
    pub buyin_known: bool,
    pub room_id: u8,
    pub game_format: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MttEntrySlice {
    pub n: u64,
    #[serde(default)]
    pub hands: u64,
    #[serde(default)]
    pub bb_per_100: Option<f64>,
    #[serde(default)]
    pub ev_bb_per_100: Option<f64>,
    #[serde(default)]
    pub nsd_bb_per_100: Option<f64>,
    pub mean_start_stack_bb: Option<f64>,
    pub late_reg_pct: Option<f64>,
    pub late_reg_count: u64,
    pub min_start_stack_bb: Option<f64>,
    pub max_start_stack_bb: Option<f64>,
    pub std_dev_bb: Option<f64>,
    pub sample_hand_uids: Vec<u64>,
}

impl MttEntrySlice {
    fn empty() -> Self {
        Self {
            n: 0,
            hands: 0,
            bb_per_100: None,
            ev_bb_per_100: None,
            nsd_bb_per_100: None,
            mean_start_stack_bb: None,
            late_reg_pct: None,
            late_reg_count: 0,
            min_start_stack_bb: None,
            max_start_stack_bb: None,
            std_dev_bb: None,
            sample_hand_uids: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MttTournamentRow {
    pub tournament_hash: String,
    pub room_id: u8,
    pub room: String,
    #[serde(default)]
    pub player_id: u64,
    #[serde(default)]
    pub player_name: String,
    pub game_format: u8,
    #[serde(default)]
    pub title: Option<String>,
    pub buyin_cents: i32,
    pub buyin_usd_cents: i32,
    pub buyin_currency: String,
    pub buyin_known: bool,
    pub first_ts: i64,
    pub last_ts: i64,
    pub hands: u64,
    pub entries: u32,
    pub reentries: u32,
    pub start_stack_bb: Option<f64>,
    pub max_stack_bb: Option<f64>,
    pub min_bb_units: i64,
    pub max_bb_units: i64,
    pub net_bb: f64,
    pub ev_bb: f64,
    pub first_hand_uid: u64,
    pub last_hand_uid: u64,
    pub late_hand_uid: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MttEntriesSummary {
    pub late_reg_threshold_bb: f64,
    pub unique_tournaments: u64,
    pub tournaments_with_reentry: u64,
    pub total_reentries: u64,
    pub total_entries: u64,
    pub reentry_tourney_pct: Option<f64>,
    pub reentry_rate_pct: Option<f64>,
    pub avg_bullets: Option<f64>,
    pub continuity_pct: Option<f64>,
    pub missing_tournament_id_hands: u64,
    pub needs_backfill: bool,
    pub initial_entries: MttEntrySlice,
    pub reentries: MttEntrySlice,
    pub all_entries: MttEntrySlice,
    #[serde(default)]
    pub tournaments: Vec<MttTournamentRow>,
    #[serde(default)]
    pub total_tournaments_count: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PotReportResult {
    pub subject_label: String,
    pub eval_ms: f64,
    pub scanned_hands: u64,
    pub matched_hands: u64,
    pub stack_edges_bb: Vec<f64>,
    pub pot_edges_bb: Vec<f64>,
    pub summary: PotBucketRow,
    pub by_position: Vec<PotBucketRow>,
    pub by_stack: Vec<PotBucketRow>,
    pub by_pot_size: Vec<PotBucketRow>,
    pub by_pot_type: Vec<PotBucketRow>,
    pub by_stas_filters: Vec<PotBucketRow>,
    #[serde(default)]
    pub by_hand_strength: Vec<PotBucketRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_br_stage: Vec<PotBucketRow>,
    pub top_won: Vec<PotTopHand>,
    pub top_lost: Vec<PotTopHand>,
    pub largest_pots: Vec<PotTopHand>,
    pub biggest_ev_diff: Vec<PotTopHand>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtt_entries: Option<MttEntriesSummary>,
}

// ============================================================================
// Internal Accumulators (strictly no medians: exact count, sum, sum_sq, min..max)
// ============================================================================

#[derive(Clone, Debug)]
struct BucketAcc {
    hands: u64,
    net_bb_sum: f64,
    net_bb_sq_sum: f64,
    ev_bb_sum: f64,
    sd_bb_sum: f64,
    nsd_bb_sum: f64,
    cash_hands: u64,
    cash_net_units_sum: i128,
    cash_currency: Option<u8>,
    cash_mixed_currency: bool,
    pot_bb_sum: f64,
    max_pot_bb: f64,
    invested_bb_sum: f64,
    won_hands: u64,
    lost_hands: u64,
    vpip_count: u64,
    pfr_count: u64,
    saw_flop_any_count: u64,
    saw_flop_count: u64,
    wtsd_count: u64,
    wwsf_won_count: u64,
    min_net_bb: f64,
    max_net_bb: f64,
    /// Fast scalar floor (`f64::NEG_INFINITY` until `sample_floor` is `Some`) for 1-cycle reject.
    sample_floor_score: f64,
    /// Deterministic bounded sample prioritized by `|net_bb|` (score, hand_uid).
    samples: Vec<(f64, u64)>,
    /// Worst retained rank after a trim with a full set of distinct hands.
    sample_floor: Option<(f64, u64)>,
}

/// Precomputed branchless per-seat delta shared across all buckets receiving the same seat.
#[derive(Clone, Copy)]
struct BucketSeatDelta {
    hand_uid: u64,
    net_bb: f64,
    net_bb_sq: f64,
    ev_bb: f64,
    sd_bb: f64,
    nsd_bb: f64,
    pot_bb: f64,
    invested_bb: f64,
    sample_score: f64,
    net_units: i128,
    won: u64,
    lost: u64,
    vpip: u64,
    pfr: u64,
    saw_flop_any: u64,
    saw_flop: u64,
    wtsd: u64,
    wwsf_won: u64,
    is_cash: bool,
    currency: u8,
}

impl BucketSeatDelta {
    #[inline(always)]
    fn from_analyzed(h: &AnalyzedHand) -> Self {
        let postflop_saw_flop = h.saw_flop && !h.allin_preflop;
        Self {
            hand_uid: h.hand_uid,
            net_bb: h.net_bb,
            net_bb_sq: h.net_bb * h.net_bb,
            ev_bb: h.ev_bb,
            sd_bb: if h.went_to_sd { h.net_bb } else { 0.0 },
            nsd_bb: if h.went_to_sd { 0.0 } else { h.net_bb },
            pot_bb: h.pot_bb,
            invested_bb: h.invested_bb,
            sample_score: h.net_bb.abs() + h.pot_bb * 0.01,
            net_units: h.net_units as i128,
            won: u64::from(h.net_bb > 1e-9),
            lost: u64::from(h.net_bb < -1e-9),
            vpip: u64::from(h.vpip),
            pfr: u64::from(h.pfr),
            saw_flop_any: u64::from(h.saw_flop),
            saw_flop: u64::from(postflop_saw_flop),
            wtsd: u64::from(postflop_saw_flop && h.went_to_sd),
            wwsf_won: u64::from(postflop_saw_flop && h.wwsf_won),
            is_cash: h.is_cash,
            currency: h.currency,
        }
    }
}

/// Stack-resident per-hand accumulator shared by hand-constant buckets (`by_pot`, `by_br_stage`,
/// `by_pot_type`, `hand_strength_unknown`, `summary`), collapsing 6-9× per-seat `BucketAcc` RMWs
/// into 1 update per hand with 100% bit-exact top-K sample parity.
struct BucketHandBatch {
    hands: u64,
    net_bb_sum: f64,
    net_bb_sq_sum: f64,
    ev_bb_sum: f64,
    sd_bb_sum: f64,
    nsd_bb_sum: f64,
    pot_bb_sum: f64,
    invested_bb_sum: f64,
    net_units: i128,
    won: u64,
    lost: u64,
    vpip: u64,
    pfr: u64,
    saw_flop_any: u64,
    saw_flop: u64,
    wtsd: u64,
    wwsf_won: u64,
    min_net_bb: f64,
    max_net_bb: f64,
    max_sample_score: f64,
    scores: [f64; 16],
    n_scores: u8,
}

impl BucketHandBatch {
    #[inline(always)]
    fn new() -> Self {
        Self {
            hands: 0,
            net_bb_sum: 0.0,
            net_bb_sq_sum: 0.0,
            ev_bb_sum: 0.0,
            sd_bb_sum: 0.0,
            nsd_bb_sum: 0.0,
            pot_bb_sum: 0.0,
            invested_bb_sum: 0.0,
            net_units: 0,
            won: 0,
            lost: 0,
            vpip: 0,
            pfr: 0,
            saw_flop_any: 0,
            saw_flop: 0,
            wtsd: 0,
            wwsf_won: 0,
            min_net_bb: f64::INFINITY,
            max_net_bb: f64::NEG_INFINITY,
            max_sample_score: f64::NEG_INFINITY,
            scores: [0.0; 16],
            n_scores: 0,
        }
    }

    #[inline(always)]
    fn push(&mut self, d: &BucketSeatDelta) {
        self.hands += 1;
        self.net_bb_sum += d.net_bb;
        self.net_bb_sq_sum += d.net_bb_sq;
        self.ev_bb_sum += d.ev_bb;
        self.sd_bb_sum += d.sd_bb;
        self.nsd_bb_sum += d.nsd_bb;
        self.pot_bb_sum += d.pot_bb;
        self.invested_bb_sum += d.invested_bb;
        self.net_units += d.net_units;
        self.won += d.won;
        self.lost += d.lost;
        self.vpip += d.vpip;
        self.pfr += d.pfr;
        self.saw_flop_any += d.saw_flop_any;
        self.saw_flop += d.saw_flop;
        self.wtsd += d.wtsd;
        self.wwsf_won += d.wwsf_won;
        self.min_net_bb = self.min_net_bb.min(d.net_bb);
        self.max_net_bb = self.max_net_bb.max(d.net_bb);
        if d.sample_score > self.max_sample_score || d.sample_score.is_nan() {
            self.max_sample_score = d.sample_score;
        }
        let idx = self.n_scores as usize;
        if idx < 16 {
            self.scores[idx] = d.sample_score;
            self.n_scores = (idx + 1) as u8;
        }
    }
}

impl BucketAcc {
    fn new() -> Self {
        Self {
            hands: 0,
            net_bb_sum: 0.0,
            net_bb_sq_sum: 0.0,
            ev_bb_sum: 0.0,
            sd_bb_sum: 0.0,
            nsd_bb_sum: 0.0,
            cash_hands: 0,
            cash_net_units_sum: 0,
            cash_currency: None,
            cash_mixed_currency: false,
            pot_bb_sum: 0.0,
            max_pot_bb: 0.0,
            invested_bb_sum: 0.0,
            won_hands: 0,
            lost_hands: 0,
            vpip_count: 0,
            pfr_count: 0,
            saw_flop_any_count: 0,
            saw_flop_count: 0,
            wtsd_count: 0,
            wwsf_won_count: 0,
            min_net_bb: f64::INFINITY,
            max_net_bb: f64::NEG_INFINITY,
            sample_floor_score: f64::NEG_INFINITY,
            samples: Vec::new(),
            sample_floor: None,
        }
    }

    #[cfg(test)]
    #[inline]
    fn add(&mut self, h: &AnalyzedHand, sample_cap: usize) {
        let delta = BucketSeatDelta::from_analyzed(h);
        self.add_delta(&delta, sample_cap);
    }

    #[inline(always)]
    fn add_delta(&mut self, d: &BucketSeatDelta, sample_cap: usize) {
        self.hands += 1;
        self.net_bb_sum += d.net_bb;
        self.net_bb_sq_sum += d.net_bb_sq;
        self.ev_bb_sum += d.ev_bb;
        self.sd_bb_sum += d.sd_bb;
        self.nsd_bb_sum += d.nsd_bb;
        if d.is_cash {
            self.cash_hands += 1;
            self.cash_net_units_sum += d.net_units;
            if !self.cash_mixed_currency {
                match self.cash_currency {
                    None => self.cash_currency = Some(d.currency),
                    Some(c) if c == d.currency => {}
                    Some(_) => self.cash_mixed_currency = true,
                }
            }
        }
        self.pot_bb_sum += d.pot_bb;
        self.max_pot_bb = self.max_pot_bb.max(d.pot_bb);
        self.invested_bb_sum += d.invested_bb;
        self.won_hands += d.won;
        self.lost_hands += d.lost;
        self.vpip_count += d.vpip;
        self.pfr_count += d.pfr;
        self.saw_flop_any_count += d.saw_flop_any;
        self.saw_flop_count += d.saw_flop;
        self.wtsd_count += d.wtsd;
        self.wwsf_won_count += d.wwsf_won;
        self.min_net_bb = self.min_net_bb.min(d.net_bb);
        self.max_net_bb = self.max_net_bb.max(d.net_bb);
        if sample_cap > 0 && !(d.sample_score < self.sample_floor_score) {
            self.push_sample_cold((d.sample_score, d.hand_uid), sample_cap);
        }
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn add_hand_batch(
        &mut self,
        b: &BucketHandBatch,
        hand_uid: u64,
        pot_bb: f64,
        is_cash: bool,
        currency: u8,
        sample_cap: usize,
    ) {
        if b.hands == 0 {
            return;
        }
        self.hands += b.hands;
        self.net_bb_sum += b.net_bb_sum;
        self.net_bb_sq_sum += b.net_bb_sq_sum;
        self.ev_bb_sum += b.ev_bb_sum;
        self.sd_bb_sum += b.sd_bb_sum;
        self.nsd_bb_sum += b.nsd_bb_sum;
        if is_cash {
            self.cash_hands += b.hands;
            self.cash_net_units_sum += b.net_units;
            if !self.cash_mixed_currency {
                match self.cash_currency {
                    None => self.cash_currency = Some(currency),
                    Some(c) if c == currency => {}
                    Some(_) => self.cash_mixed_currency = true,
                }
            }
        }
        self.pot_bb_sum += b.pot_bb_sum;
        self.max_pot_bb = self.max_pot_bb.max(pot_bb);
        self.invested_bb_sum += b.invested_bb_sum;
        self.won_hands += b.won;
        self.lost_hands += b.lost;
        self.vpip_count += b.vpip;
        self.pfr_count += b.pfr;
        self.saw_flop_any_count += b.saw_flop_any;
        self.saw_flop_count += b.saw_flop;
        self.wtsd_count += b.wtsd;
        self.wwsf_won_count += b.wwsf_won;
        self.min_net_bb = self.min_net_bb.min(b.min_net_bb);
        self.max_net_bb = self.max_net_bb.max(b.max_net_bb);
        if sample_cap > 0 && !(b.max_sample_score < self.sample_floor_score) {
            for &sc in &b.scores[..b.n_scores as usize] {
                if !(sc < self.sample_floor_score) {
                    self.push_sample_cold((sc, hand_uid), sample_cap);
                }
            }
        }
    }

    #[cfg(test)]
    #[inline]
    fn push_sample(&mut self, item: (f64, u64), cap: usize) {
        if cap > 0 && !(item.0 < self.sample_floor_score) {
            self.push_sample_cold(item, cap);
        }
    }

    #[cold]
    #[inline(never)]
    fn push_sample_cold(&mut self, item: (f64, u64), cap: usize) {
        if let Some(floor) = &self.sample_floor {
            if cmp_sample_desc(&item, floor) != Ordering::Less {
                return;
            }
        }
        self.samples.push(item);
        if self.samples.len() >= cap * 2 {
            trim_top_samples(&mut self.samples, cap);
            self.sample_floor = self.samples.get(cap - 1).copied();
            self.sample_floor_score = self.sample_floor.map_or(f64::NEG_INFINITY, |(s, _)| s);
        }
    }

    fn merge(&mut self, other: Self, sample_cap: usize) {
        if other.hands == 0 {
            return;
        }
        self.hands += other.hands;
        self.net_bb_sum += other.net_bb_sum;
        self.net_bb_sq_sum += other.net_bb_sq_sum;
        self.ev_bb_sum += other.ev_bb_sum;
        self.sd_bb_sum += other.sd_bb_sum;
        self.nsd_bb_sum += other.nsd_bb_sum;
        if other.cash_hands > 0 {
            self.cash_hands += other.cash_hands;
            self.cash_net_units_sum += other.cash_net_units_sum;
            if other.cash_mixed_currency {
                self.cash_mixed_currency = true;
            } else if !self.cash_mixed_currency {
                match (self.cash_currency, other.cash_currency) {
                    (None, c) => self.cash_currency = c,
                    (Some(a), Some(b)) if a != b => self.cash_mixed_currency = true,
                    _ => {}
                }
            }
        }
        self.pot_bb_sum += other.pot_bb_sum;
        if other.max_pot_bb > self.max_pot_bb {
            self.max_pot_bb = other.max_pot_bb;
        }
        self.invested_bb_sum += other.invested_bb_sum;
        self.won_hands += other.won_hands;
        self.lost_hands += other.lost_hands;
        self.vpip_count += other.vpip_count;
        self.pfr_count += other.pfr_count;
        self.saw_flop_any_count += other.saw_flop_any_count;
        self.saw_flop_count += other.saw_flop_count;
        self.wtsd_count += other.wtsd_count;
        self.wwsf_won_count += other.wwsf_won_count;
        if other.min_net_bb < self.min_net_bb {
            self.min_net_bb = other.min_net_bb;
        }
        if other.max_net_bb > self.max_net_bb {
            self.max_net_bb = other.max_net_bb;
        }
        if sample_cap > 0 && !other.samples.is_empty() {
            self.samples.extend(other.samples);
            trim_top_samples(&mut self.samples, sample_cap);
            self.sample_floor = self.samples.get(sample_cap - 1).copied();
            self.sample_floor_score = self.sample_floor.map_or(f64::NEG_INFINITY, |(s, _)| s);
        }
    }

    fn merge_ref(&mut self, other: &Self, sample_cap: usize) {
        if other.hands == 0 {
            return;
        }
        self.hands += other.hands;
        self.net_bb_sum += other.net_bb_sum;
        self.net_bb_sq_sum += other.net_bb_sq_sum;
        self.ev_bb_sum += other.ev_bb_sum;
        self.sd_bb_sum += other.sd_bb_sum;
        self.nsd_bb_sum += other.nsd_bb_sum;
        if other.cash_hands > 0 {
            self.cash_hands += other.cash_hands;
            self.cash_net_units_sum += other.cash_net_units_sum;
            if other.cash_mixed_currency {
                self.cash_mixed_currency = true;
            } else if !self.cash_mixed_currency {
                match (self.cash_currency, other.cash_currency) {
                    (None, c) => self.cash_currency = c,
                    (Some(a), Some(b)) if a != b => self.cash_mixed_currency = true,
                    _ => {}
                }
            }
        }
        self.pot_bb_sum += other.pot_bb_sum;
        if other.max_pot_bb > self.max_pot_bb {
            self.max_pot_bb = other.max_pot_bb;
        }
        self.invested_bb_sum += other.invested_bb_sum;
        self.won_hands += other.won_hands;
        self.lost_hands += other.lost_hands;
        self.vpip_count += other.vpip_count;
        self.pfr_count += other.pfr_count;
        self.saw_flop_any_count += other.saw_flop_any_count;
        self.saw_flop_count += other.saw_flop_count;
        self.wtsd_count += other.wtsd_count;
        self.wwsf_won_count += other.wwsf_won_count;
        if other.min_net_bb < self.min_net_bb {
            self.min_net_bb = other.min_net_bb;
        }
        if other.max_net_bb > self.max_net_bb {
            self.max_net_bb = other.max_net_bb;
        }
        if sample_cap > 0 && !other.samples.is_empty() {
            self.samples.extend_from_slice(&other.samples);
            trim_top_samples(&mut self.samples, sample_cap);
            self.sample_floor = self.samples.get(sample_cap - 1).copied();
            self.sample_floor_score = self.sample_floor.map_or(f64::NEG_INFINITY, |(s, _)| s);
        }
    }

    fn into_row(mut self, key: String, label: String, sample_cap: usize) -> PotBucketRow {
        let n = self.hands;
        if n == 0 {
            return PotBucketRow {
                key,
                label,
                hands: 0,
                net_bb: 0.0,
                bb_per_100: None,
                ev_bb: 0.0,
                ev_bb_per_100: None,
                sd_bb: 0.0,
                nsd_bb: 0.0,
                sd_bb_per_100: None,
                nsd_bb_per_100: None,
                is_cash: false,
                net_money: None,
                currency: None,
                mean_pot_bb: None,
                max_pot_bb: None,
                mean_invested_bb: None,
                won_hands: 0,
                lost_hands: 0,
                win_pct: None,
                vpip_pct: None,
                pfr_pct: None,
                saw_flop_pct: None,
                wtsd_pct: None,
                wwsf_pct: None,
                min_net_bb: None,
                max_net_bb: None,
                std_dev_bb: None,
                sample_hand_uids: Vec::new(),
            };
        }
        let nf = n as f64;
        let mean_net = self.net_bb_sum / nf;
        let var = (self.net_bb_sq_sum / nf - mean_net * mean_net).max(0.0);
        let std_dev = var.sqrt();
        trim_top_samples(&mut self.samples, sample_cap);
        let sample_hand_uids: Vec<u64> = self.samples.into_iter().map(|(_, uid)| uid).collect();
        let sf = self.saw_flop_count;
        let is_cash = self.cash_hands == n;
        let (net_money, currency) = if is_cash && !self.cash_mixed_currency {
            (
                Some(round2(self.cash_net_units_sum as f64 / 10_000.0)),
                self.cash_currency
                    .map(|c| currency_code_str(c).to_string()),
            )
        } else {
            (None, None)
        };
        PotBucketRow {
            key,
            label,
            hands: n,
            net_bb: round2(self.net_bb_sum),
            bb_per_100: Some(round2(self.net_bb_sum * 100.0 / nf)),
            ev_bb: round2(self.ev_bb_sum),
            ev_bb_per_100: Some(round2(self.ev_bb_sum * 100.0 / nf)),
            sd_bb: round2(self.sd_bb_sum),
            nsd_bb: round2(self.nsd_bb_sum),
            sd_bb_per_100: Some(round2(self.sd_bb_sum * 100.0 / nf)),
            nsd_bb_per_100: Some(round2(self.nsd_bb_sum * 100.0 / nf)),
            is_cash,
            net_money,
            currency,
            mean_pot_bb: Some(round2(self.pot_bb_sum / nf)),
            max_pot_bb: Some(round2(self.max_pot_bb)),
            mean_invested_bb: Some(round2(self.invested_bb_sum / nf)),
            won_hands: self.won_hands,
            lost_hands: self.lost_hands,
            win_pct: Some(round1(self.won_hands as f64 * 100.0 / nf)),
            vpip_pct: Some(round1(self.vpip_count as f64 * 100.0 / nf)),
            pfr_pct: Some(round1(self.pfr_count as f64 * 100.0 / nf)),
            saw_flop_pct: Some(round1(self.saw_flop_any_count as f64 * 100.0 / nf)),
            wtsd_pct: if sf > 0 {
                Some(round1(self.wtsd_count as f64 * 100.0 / sf as f64))
            } else {
                None
            },
            wwsf_pct: if sf > 0 {
                Some(round1(self.wwsf_won_count as f64 * 100.0 / sf as f64))
            } else {
                None
            },
            min_net_bb: Some(round2(self.min_net_bb)),
            max_net_bb: Some(round2(self.max_net_bb)),
            std_dev_bb: Some(round2(std_dev)),
            sample_hand_uids,
        }
    }
}

#[inline]
fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[inline]
fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

#[inline]
fn cmp_sample_desc(a: &(f64, u64), b: &(f64, u64)) -> Ordering {
    b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1))
}

fn trim_top_samples(buf: &mut Vec<(f64, u64)>, cap: usize) {
    if buf.is_empty() || cap == 0 {
        buf.clear();
        return;
    }
    buf.sort_unstable_by(cmp_sample_desc);
    // Dedup same hand_uid while preserving highest score
    let mut seen = std::collections::HashSet::with_capacity(cap.min(buf.len()));
    buf.retain(|(_, uid)| seen.len() < cap && seen.insert(*uid));
}

struct TopHandBuf {
    items: Vec<PotTopHand>,
    /// Lower bound score required to enter once trimmed to `cap` (`f64::NEG_INFINITY` until full).
    min_score: f64,
}

impl TopHandBuf {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            min_score: f64::NEG_INFINITY,
        }
    }

    #[inline]
    fn would_accept(&self, score: f64) -> bool {
        score >= self.min_score
    }

    fn push<F, S>(&mut self, item: PotTopHand, cap: usize, cmp_desc: F, score_of: S)
    where
        F: Fn(&PotTopHand, &PotTopHand) -> Ordering,
        S: Fn(&PotTopHand) -> f64,
    {
        if cap == 0 {
            return;
        }
        self.items.push(item);
        if self.items.len() >= cap * 2 {
            trim_top_hands(&mut self.items, cap, &cmp_desc);
            if self.items.len() >= cap {
                if let Some(last) = self.items.last() {
                    self.min_score = score_of(last) - 0.02;
                }
            }
        }
    }

    fn merge<F, S>(&mut self, other: Self, cap: usize, cmp_desc: F, score_of: S)
    where
        F: Fn(&PotTopHand, &PotTopHand) -> Ordering,
        S: Fn(&PotTopHand) -> f64,
    {
        if cap == 0 || other.items.is_empty() {
            return;
        }
        self.items.extend(other.items);
        trim_top_hands(&mut self.items, cap, &cmp_desc);
        if self.items.len() >= cap {
            if let Some(last) = self.items.last() {
                self.min_score = score_of(last) - 0.02;
            }
        }
    }

    fn finish<F>(mut self, cap: usize, cmp_desc: F) -> Vec<PotTopHand>
    where
        F: Fn(&PotTopHand, &PotTopHand) -> Ordering,
    {
        trim_top_hands(&mut self.items, cap, cmp_desc);
        self.items
    }
}

fn trim_top_hands<F>(buf: &mut Vec<PotTopHand>, cap: usize, cmp_desc: F)
where
    F: Fn(&PotTopHand, &PotTopHand) -> Ordering,
{
    if buf.is_empty() || cap == 0 {
        buf.clear();
        return;
    }
    buf.sort_unstable_by(cmp_desc);
    let mut seen = std::collections::HashSet::with_capacity(cap.min(buf.len()));
    buf.retain(|h| seen.len() < cap && seen.insert(h.hand_uid));
}

#[inline]
fn cmp_won(a: &PotTopHand, b: &PotTopHand) -> Ordering {
    b.net_bb
        .total_cmp(&a.net_bb)
        .then_with(|| b.hand_uid.cmp(&a.hand_uid))
        .then_with(|| a.player_id.cmp(&b.player_id))
        .then_with(|| a.seat_idx.cmp(&b.seat_idx))
}

#[inline]
fn cmp_lost(a: &PotTopHand, b: &PotTopHand) -> Ordering {
    a.net_bb
        .total_cmp(&b.net_bb)
        .then_with(|| b.hand_uid.cmp(&a.hand_uid))
        .then_with(|| a.player_id.cmp(&b.player_id))
        .then_with(|| a.seat_idx.cmp(&b.seat_idx))
}

#[inline]
fn cmp_largest_pot(a: &PotTopHand, b: &PotTopHand) -> Ordering {
    b.pot_bb
        .total_cmp(&a.pot_bb)
        .then_with(|| b.hand_uid.cmp(&a.hand_uid))
        .then_with(|| b.net_bb.total_cmp(&a.net_bb))
        .then_with(|| a.player_id.cmp(&b.player_id))
        .then_with(|| a.seat_idx.cmp(&b.seat_idx))
}

#[inline]
fn cmp_ev_diff(a: &PotTopHand, b: &PotTopHand) -> Ordering {
    let da = (a.net_bb - a.ev_bb).abs();
    let db = (b.net_bb - b.ev_bb).abs();
    db.total_cmp(&da)
        .then_with(|| b.hand_uid.cmp(&a.hand_uid))
        .then_with(|| b.net_bb.total_cmp(&a.net_bb))
        .then_with(|| a.player_id.cmp(&b.player_id))
        .then_with(|| a.seat_idx.cmp(&b.seat_idx))
}

// ============================================================================
// Single-Hand Event Analyzer (zero heap allocs per hand!)
// ============================================================================

struct AnalyzedHand {
    hand_uid: u64,
    hero_pos_u8: u8,
    net_bb: f64,
    net_units: i64,
    ev_bb: f64,
    postflop_net_bb: f64,
    pot_bb: f64,
    pot_units: i64,
    invested_bb: f64,
    stack_bb: f64,
    avg_table_stack_units: f64,
    pot_type: PotTypeFilter,
    is_cash: bool,
    currency: u8,
    is_bvb: bool,
    players_on_flop: u8,
    allin_preflop: bool,
    saw_flop: bool,
    went_to_sd: bool,
    vpip: bool,
    pfr: bool,
    wwsf_won: bool,
    busted: bool,
    stas_mask: u8,
    br_stage_u8: u8,
    n_players: u8,
    strength_slot: Option<u8>,
}

/// Shared hand-level event scan result reused across all seats (6-9x faster on Pool / multi-seat scans).
pub(super) struct HandPotShared {
    pub pot: Units,
    pub first_collect_pot: Units,
    pub seen_stack_mask: u16,
    pub table_stack_sum: i128,
    pub table_stack_cnt: u8,
    pub pf_raises: u8,
    pub pf_limps: u8,
    pub pf_allin_mask: u16,
    pub pf_folded_mask: u16,
    pub pf_nonfold_seats_mask: u16,
    pub sb_seat: u8,
    pub bb_seat: u8,
    pub flop_players_from_ev: u8,
    pub has_postflop_decision: bool,
    pub seat_inv_excl_ante: [Units; 16],
    pub seat_inv_preflop: [Units; 16],
    pub seat_folded_street: [u8; 16],
    pub seat_first_eff_stack: [Units; 16],
    pub top1_pf_stack: Units,
    pub top1_pf_seat: u8,
    pub top2_pf_stack: Units,
}

pub(super) fn analyze_hand_shared(hand: &HandRec, events: &[EventV2Rec]) -> HandPotShared {
    let strict_allin_mask = ev_flags::STRICT_ALLIN | ev_flags::ALLIN_ON_POST;

    let mut pot: Units = hand.splash_units.max(0);
    let mut first_collect_pot: Units = 0;
    let mut seen_stack_mask: u16 = 0;
    let mut table_stack_sum: i128 = 0;
    let mut table_stack_cnt: u8 = 0;

    let mut pf_raises: u8 = 0;
    let mut pf_limps: u8 = 0;
    let mut pf_allin_mask: u16 = 0;
    let mut pf_folded_mask: u16 = 0;
    let mut pf_nonfold_seats_mask: u16 = 0;
    let mut sb_seat: u8 = 0xFF;
    let mut bb_seat: u8 = 0xFF;
    let mut flop_players_from_ev: u8 = 0;
    let mut has_postflop_decision: bool = false;

    let mut seat_inv_excl_ante = [0 as Units; 16];
    let mut seat_inv_preflop = [0 as Units; 16];
    let mut seat_folded_street = [0xFFu8; 16];
    let mut seat_first_eff_stack = [0 as Units; 16];
    let mut seat_max_pf_stack = [0 as Units; 16];
    let mut other_max_pf_stack: Units = 0;

    for ev in events {
        let act = ActionKind::from_u8(ev.action);
        let seat = ev.actor_seat;
        let in_range = (seat as usize) < 16;
        let s = seat as usize;
        let seat_bit = if in_range { 1u16 << seat } else { 0 };

        if in_range && ev.own_stack_before > 0 && (seen_stack_mask & seat_bit) == 0 {
            seen_stack_mask |= seat_bit;
            table_stack_sum += ev.own_stack_before as i128;
            table_stack_cnt += 1;
        }

        if ev.street == 0 {
            let is_pf_strict_ai = (ev.flags & strict_allin_mask) != 0
                || ((act.is_post()
                    || matches!(
                        act,
                        ActionKind::Call | ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn
                    ))
                    && ev.own_stack_before > 0
                    && ev.amount >= ev.own_stack_before);
            if is_pf_strict_ai {
                pf_allin_mask |= seat_bit;
            }
            if in_range {
                if ev.own_stack_before > seat_max_pf_stack[s] {
                    seat_max_pf_stack[s] = ev.own_stack_before;
                }
                if seat_first_eff_stack[s] == 0
                    && act.is_decision()
                    && ev.eff_stack_at_decision > 0
                {
                    seat_first_eff_stack[s] = ev.eff_stack_at_decision;
                }
            } else if ev.own_stack_before > other_max_pf_stack {
                other_max_pf_stack = ev.own_stack_before;
            }
        }
        if ev.street >= 1 && act.is_decision() {
            has_postflop_decision = true;
        }
        if ev.street == 1 && flop_players_from_ev == 0 && ev.players_in_pot > 0 {
            flop_players_from_ev = ev.players_in_pot;
        }

        match act {
            ActionKind::PostAnte => {
                pot += ev.amount;
                if in_range && ev.street == 0 {
                    seat_inv_preflop[s] += ev.amount;
                }
            }
            ActionKind::PostSb => {
                pot += ev.amount;
                if sb_seat == 0xFF {
                    sb_seat = seat;
                }
                if in_range {
                    seat_inv_excl_ante[s] += ev.amount;
                    if ev.street == 0 {
                        seat_inv_preflop[s] += ev.amount;
                    }
                }
            }
            ActionKind::PostBb => {
                pot += ev.amount;
                if bb_seat == 0xFF {
                    bb_seat = seat;
                }
                if in_range {
                    seat_inv_excl_ante[s] += ev.amount;
                    if ev.street == 0 {
                        seat_inv_preflop[s] += ev.amount;
                    }
                }
            }
            ActionKind::PostDead | ActionKind::PostStraddle | ActionKind::PostAutoAllin => {
                pot += ev.amount;
                if in_range {
                    seat_inv_excl_ante[s] += ev.amount;
                    if ev.street == 0 {
                        seat_inv_preflop[s] += ev.amount;
                    }
                }
            }
            ActionKind::Call => {
                pot += ev.amount;
                if ev.street == 0 {
                    pf_nonfold_seats_mask |= seat_bit;
                    if pf_raises == 0 {
                        pf_limps = pf_limps.saturating_add(1);
                    }
                }
                if in_range {
                    seat_inv_excl_ante[s] += ev.amount;
                    if ev.street == 0 {
                        seat_inv_preflop[s] += ev.amount;
                    }
                }
            }
            ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => {
                pot += ev.amount;
                if ev.street == 0 {
                    pf_nonfold_seats_mask |= seat_bit;
                    if (act != ActionKind::AllIn || (ev.flags & ev_flags::IS_AGGRESSIVE) != 0)
                        && (ev.flags & ev_flags::INCOMPLETE_ALLIN) == 0
                    {
                        pf_raises = pf_raises.saturating_add(1);
                    }
                }
                if in_range {
                    seat_inv_excl_ante[s] += ev.amount;
                    if ev.street == 0 {
                        seat_inv_preflop[s] += ev.amount;
                    }
                }
            }
            ActionKind::Check => {
                if ev.street == 0 {
                    pf_nonfold_seats_mask |= seat_bit;
                }
            }
            ActionKind::Fold => {
                if ev.street == 0 {
                    pf_folded_mask |= seat_bit;
                }
                if in_range && ev.street < seat_folded_street[s] {
                    seat_folded_street[s] = ev.street;
                }
            }
            ActionKind::UncalledReturn => {
                pot = (pot - ev.amount).max(0);
                if in_range {
                    seat_inv_excl_ante[s] -= ev.amount;
                    if ev.street == 0 {
                        seat_inv_preflop[s] -= ev.amount;
                    }
                }
            }
            ActionKind::Collect | ActionKind::CashOut => {
                if first_collect_pot == 0 && ev.pot_before > 0 {
                    first_collect_pot = ev.pot_before;
                }
            }
            _ => {}
        }
    }

    let mut top1_pf_stack: Units = other_max_pf_stack;
    let mut top1_pf_seat: u8 = 0xFF;
    let mut top2_pf_stack: Units = 0;
    for (idx, &st) in seat_max_pf_stack.iter().enumerate() {
        if st > top1_pf_stack {
            top2_pf_stack = top1_pf_stack;
            top1_pf_stack = st;
            top1_pf_seat = idx as u8;
        } else if st > top2_pf_stack {
            top2_pf_stack = st;
        }
    }

    HandPotShared {
        pot,
        first_collect_pot,
        seen_stack_mask,
        table_stack_sum,
        table_stack_cnt,
        pf_raises,
        pf_limps,
        pf_allin_mask,
        pf_folded_mask,
        pf_nonfold_seats_mask,
        sb_seat,
        bb_seat,
        flop_players_from_ev,
        has_postflop_decision,
        seat_inv_excl_ante,
        seat_inv_preflop,
        seat_folded_street,
        seat_first_eff_stack,
        top1_pf_stack,
        top1_pf_seat,
        top2_pf_stack,
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn build_analyzed_hand_from_parts(
    hand: &HandRec,
    player: &PlayerHandRec,
    final_pot_units: Units,
    table_stack_sum_in: i128,
    table_stack_cnt_in: u8,
    seen_stack_mask: u16,
    pf_raises: u8,
    pf_limps: u8,
    pf_allin_mask_in: u16,
    pf_folded_mask: u16,
    pf_nonfold_seats_mask: u16,
    sb_seat: u8,
    bb_seat: u8,
    flop_players_from_ev: u8,
    has_postflop_decision: bool,
    hero_inv_excl_ante: Units,
    hero_inv_preflop: Units,
    hero_folded_street: u8,
    hero_first_eff_stack: Units,
    max_other_stack: Units,
    stack_basis: PotReportStackBasis,
    hand_strength_street: Option<HandStrengthStreet>,
) -> AnalyzedHand {
    let hero_seat = player.seat_idx;
    let bb = (hand.bb_units.max(1)) as f64;
    let hero_pos_u8 = canonical_hero_position(hand, player);
    let net_bb = player.net_units as f64 / bb;
    let ev_bb = player.ev_net_units as f64 / bb;
    let saw_flop_flag = (player.preflop_flags & pf_flags::SAW_FLOP) != 0;
    let went_to_sd = (player.preflop_flags & pf_flags::WENT_TO_SD) != 0;
    let vpip = (player.preflop_flags & pf_flags::VPIP) != 0;
    let pfr = (player.preflop_flags & pf_flags::PFR) != 0;
    let is_tourney = GameFormat::from_u8(hand.format).is_tournament();
    let busted = is_tourney && (player.starting_stack + player.net_units) <= 100;

    let hero_bit = 1u16 << hero_seat;
    let mut table_stack_sum = table_stack_sum_in;
    let mut table_stack_cnt = table_stack_cnt_in;
    if player.starting_stack > 0 && (seen_stack_mask & hero_bit) == 0 {
        table_stack_sum += player.starting_stack as i128;
        table_stack_cnt += 1;
    }
    let avg_table_stack_units = if table_stack_cnt > 0 {
        table_stack_sum as f64 / table_stack_cnt as f64
    } else {
        player.starting_stack.max(0) as f64
    };

    let hero_folded_pf = (pf_folded_mask & hero_bit) != 0;
    let mut pf_allin_mask = pf_allin_mask_in;
    let hero_strict_allin_pf = (pf_allin_mask & hero_bit) != 0
        || (!hero_folded_pf
            && player.starting_stack > 0
            && (player.starting_stack - hero_inv_preflop) <= 0);
    if hero_strict_allin_pf {
        pf_allin_mask |= hero_bit;
    }
    let nonfolded_pf_count = hand
        .n_players
        .saturating_sub(pf_folded_mask.count_ones() as u8);
    let pf_allin_nonfolded = (pf_allin_mask & !pf_folded_mask).count_ones() as u8;
    let active_players_at_flop = nonfolded_pf_count.saturating_sub(pf_allin_nonfolded);
    let any_pf_strict_allin = pf_allin_nonfolded > 0 || hero_strict_allin_pf;

    let pot_bb = final_pot_units.max(0) as f64 / bb;
    let invested_bb = hero_inv_excl_ante.max(0) as f64 / bb;

    let saw_flop = saw_flop_flag || (hand.board_lens[0] >= 3 && !hero_folded_pf);
    let strength_slot = hand_strength_street.and_then(|hs_street| {
        let saw_turn = saw_flop
            && hand.board_lens[0] >= 4
            && ((player.preflop_flags & pf_flags::SAW_TURN) != 0 || hero_folded_street > 1);
        let saw_river = saw_turn
            && hand.board_lens[0] >= 5
            && ((player.preflop_flags & pf_flags::SAW_RIVER) != 0 || hero_folded_street > 2);
        let target_street = match hs_street {
            HandStrengthStreet::Last => {
                if saw_river {
                    Some(pd_model::Street::River)
                } else if saw_turn {
                    Some(pd_model::Street::Turn)
                } else if saw_flop {
                    Some(pd_model::Street::Flop)
                } else {
                    None
                }
            }
            HandStrengthStreet::Flop => saw_flop.then_some(pd_model::Street::Flop),
            HandStrengthStreet::Turn => saw_turn.then_some(pd_model::Street::Turn),
            HandStrengthStreet::River => saw_river.then_some(pd_model::Street::River),
        };
        target_street
            .and_then(|st| crate::distributions::resolve_postflop_strength_slot(hand, player, st))
    });
    let allin_pf = saw_flop
        && (any_pf_strict_allin || (!has_postflop_decision && hand.board_lens[0] >= 5))
        && (hero_strict_allin_pf || active_players_at_flop <= 1);
    let postflop_saw_flop = saw_flop && !allin_pf;
    let wwsf_won = postflop_saw_flop
        && ((player.preflop_flags & (pf_flags::WWSF_WON | pf_flags::WON_ANY_POT)) != 0);

    let players_on_flop = if saw_flop {
        if flop_players_from_ev >= 2 {
            flop_players_from_ev
        } else {
            nonfolded_pf_count.max(2)
        }
    } else {
        0
    };

    let hero_is_blind = hero_pos_u8 == Position::Sb as u8 || hero_pos_u8 == Position::Bb as u8;
    let blinds_mask = (if sb_seat < 16 { 1u16 << sb_seat } else { 0 })
        | (if bb_seat < 16 { 1u16 << bb_seat } else { 0 });
    let is_bvb = hero_is_blind
        && blinds_mask.count_ones() == 2
        && (pf_nonfold_seats_mask & !blinds_mask) == 0
        && (pf_nonfold_seats_mask & blinds_mask) != 0;

    let pot_type = if pf_raises == 0 {
        if pf_limps > 0 {
            PotTypeFilter::Limped
        } else {
            PotTypeFilter::Unopened
        }
    } else if pf_raises == 1 {
        PotTypeFilter::Srp
    } else if pf_raises == 2 {
        PotTypeFilter::ThreeBet
    } else {
        PotTypeFilter::FourBetPlus
    };

    let stack_units = match stack_basis {
        PotReportStackBasis::Own => player.starting_stack,
        PotReportStackBasis::Effective => {
            if hero_first_eff_stack > 0 {
                hero_first_eff_stack
            } else if max_other_stack > 0 {
                player.starting_stack.min(max_other_stack)
            } else {
                player.starting_stack
            }
        }
    };
    let stack_bb = stack_units.max(0) as f64 / bb;

    let postflop_net_bb = if postflop_saw_flop {
        (player.net_units + hero_inv_preflop) as f64 / bb
    } else {
        0.0
    };

    let bb_u = hand.bb_units.max(1) as i128;
    let abs_net_u = (player.net_units as i128).abs();
    let mut stas_mask = 0u8;
    if !allin_pf && saw_flop && abs_net_u >= 2 * bb_u && abs_net_u <= 13 * bb_u {
        stas_mask |= StasFilterTag::Net2To13.bit();
    }
    if !allin_pf && saw_flop && abs_net_u >= 13 * bb_u && abs_net_u <= 30 * bb_u {
        stas_mask |= StasFilterTag::Net13To30.bit();
    }
    if !allin_pf && abs_net_u > 30 * bb_u {
        stas_mask |= StasFilterTag::NetGt30.bit();
    }
    if !allin_pf && saw_flop && players_on_flop == 3 {
        stas_mask |= StasFilterTag::Way3Flop.bit();
    }
    if allin_pf {
        stas_mask |= StasFilterTag::AllinPf.bit();
    }
    if busted {
        stas_mask |= StasFilterTag::Bust.bit();
    }

    let br_stage_u8 = hand.battle_royale_stage().map_or(0, |s| s as u8);
    let n_players = hand.n_players;

    AnalyzedHand {
        hand_uid: hand.hand_uid,
        hero_pos_u8,
        net_bb,
        net_units: player.net_units,
        ev_bb,
        postflop_net_bb,
        pot_bb,
        pot_units: final_pot_units,
        invested_bb,
        stack_bb,
        avg_table_stack_units,
        pot_type,
        is_cash: !is_tourney,
        currency: hand.currency,
        is_bvb,
        players_on_flop,
        allin_preflop: allin_pf,
        saw_flop,
        went_to_sd,
        vpip,
        pfr,
        wwsf_won,
        busted,
        stas_mask,
        br_stage_u8,
        n_players,
        strength_slot,
    }
}

#[inline]
fn analyze_seat_from_shared(
    hand: &HandRec,
    player: &PlayerHandRec,
    shared: &HandPotShared,
    events: &[EventV2Rec],
    stack_basis: PotReportStackBasis,
    allin_mode: AllInMode,
    hand_strength_street: Option<HandStrengthStreet>,
) -> AnalyzedHand {
    let hero_seat = player.seat_idx;
    if hero_seat >= 16 {
        return analyze_hand(
            hand,
            player,
            events,
            stack_basis,
            allin_mode,
            hand_strength_street,
        );
    }
    let s = hero_seat as usize;
    let max_other_stack = if shared.top1_pf_seat == hero_seat {
        shared.top2_pf_stack
    } else {
        shared.top1_pf_stack
    };
    build_analyzed_hand_from_parts(
        hand,
        player,
        shared.pot.max(shared.first_collect_pot),
        shared.table_stack_sum,
        shared.table_stack_cnt,
        shared.seen_stack_mask,
        shared.pf_raises,
        shared.pf_limps,
        shared.pf_allin_mask,
        shared.pf_folded_mask,
        shared.pf_nonfold_seats_mask,
        shared.sb_seat,
        shared.bb_seat,
        shared.flop_players_from_ev,
        shared.has_postflop_decision,
        shared.seat_inv_excl_ante[s],
        shared.seat_inv_preflop[s],
        shared.seat_folded_street[s],
        shared.seat_first_eff_stack[s],
        max_other_stack,
        stack_basis,
        hand_strength_street,
    )
}

#[inline]
fn analyze_seat_from_pot_meta(
    hand: &HandRec,
    player: &PlayerHandRec,
    meta: &pot_meta_sidecar::PotMetaSegment,
    h_idx: usize,
    stack_basis: PotReportStackBasis,
    hand_strength_street: Option<HandStrengthStreet>,
) -> Option<AnalyzedHand> {
    let hm = meta.hand(h_idx)?;
    let sv = meta.seat_vals(&hm, player.seat_idx)?;
    let max_other_stack = if hm.top1_pf_seat == player.seat_idx {
        hm.top2_pf_stack
    } else {
        hm.top1_pf_stack
    };
    Some(build_analyzed_hand_from_parts(
        hand,
        player,
        hm.final_pot_units,
        hm.table_stack_sum as i128,
        hm.table_stack_cnt,
        hm.seen_stack_mask,
        hm.pf_raises,
        hm.pf_limps,
        hm.pf_allin_mask,
        hm.pf_folded_mask,
        hm.pf_nonfold_seats_mask,
        hm.sb_seat,
        hm.bb_seat,
        hm.flop_players_from_ev,
        hm.has_postflop_decision(),
        sv.inv_excl_ante,
        sv.inv_preflop,
        sv.folded_street,
        sv.first_eff_stack,
        max_other_stack,
        stack_basis,
        hand_strength_street,
    ))
}

fn analyze_hand(
    hand: &HandRec,
    player: &PlayerHandRec,
    events: &[EventV2Rec],
    stack_basis: PotReportStackBasis,
    _allin_mode: AllInMode,
    hand_strength_street: Option<HandStrengthStreet>,
) -> AnalyzedHand {
    let bb = (hand.bb_units.max(1)) as f64;
    let hero_seat = player.seat_idx;
    let hero_pos_u8 = canonical_hero_position(hand, player);
    let net_bb = player.net_units as f64 / bb;
    let ev_bb = player.ev_net_units as f64 / bb;
    let saw_flop_flag = (player.preflop_flags & pf_flags::SAW_FLOP) != 0;
    let went_to_sd = (player.preflop_flags & pf_flags::WENT_TO_SD) != 0;
    let vpip = (player.preflop_flags & pf_flags::VPIP) != 0;
    let pfr = (player.preflop_flags & pf_flags::PFR) != 0;
    let is_tourney = GameFormat::from_u8(hand.format).is_tournament();
    let busted = is_tourney && (player.starting_stack + player.net_units) <= 100;

    // Canonical preflop all-in pot filter uses STRICT all-in only (never `H2n15Bb`).
    let strict_allin_mask = ev_flags::STRICT_ALLIN | ev_flags::ALLIN_ON_POST;

    let mut pot: Units = hand.splash_units.max(0);
    let mut first_collect_pot: Units = 0;
    let mut hero_inv_excl_ante: Units = 0;
    let mut hero_inv_preflop: Units = 0;
    let mut hero_folded_pf = false;
    let mut hero_folded_street: u8 = 0xFF;
    let mut hero_first_eff_stack: Units = 0;
    let mut max_other_stack: Units = 0;
    let mut seen_stack_mask: u16 = 0;
    let mut table_stack_sum: i128 = 0;
    let mut table_stack_cnt: u8 = 0;

    let mut pf_raises: u8 = 0;
    let mut pf_limps: u8 = 0;
    let mut pf_allin_mask: u16 = 0;
    let mut pf_folded_mask: u16 = 0;
    let mut pf_nonfold_seats_mask: u16 = 0;
    let mut sb_seat: u8 = 0xFF;
    let mut bb_seat: u8 = 0xFF;
    let mut flop_players_from_ev: u8 = 0;
    let mut has_postflop_decision: bool = false;

    for ev in events {
        let act = ActionKind::from_u8(ev.action);
        let seat = ev.actor_seat;
        let seat_bit = if seat < 16 { 1u16 << seat } else { 0 };

        if seat < 16 && ev.own_stack_before > 0 && (seen_stack_mask & seat_bit) == 0 {
            seen_stack_mask |= seat_bit;
            table_stack_sum += ev.own_stack_before as i128;
            table_stack_cnt += 1;
        }

        if ev.street == 0 {
            let is_pf_strict_ai = (ev.flags & strict_allin_mask) != 0
                || ((act.is_post()
                    || matches!(
                        act,
                        ActionKind::Call | ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn
                    ))
                    && ev.own_stack_before > 0
                    && ev.amount >= ev.own_stack_before);
            if is_pf_strict_ai {
                pf_allin_mask |= seat_bit;
            }
        }
        if ev.street >= 1 && act.is_decision() {
            has_postflop_decision = true;
        }

        if seat != hero_seat && ev.street == 0 && ev.own_stack_before > max_other_stack {
            max_other_stack = ev.own_stack_before;
        }
        if seat == hero_seat && ev.street == 0 && hero_first_eff_stack == 0 && act.is_decision() {
            if ev.eff_stack_at_decision > 0 {
                hero_first_eff_stack = ev.eff_stack_at_decision;
            }
        }
        if ev.street == 1 && flop_players_from_ev == 0 && ev.players_in_pot > 0 {
            flop_players_from_ev = ev.players_in_pot;
        }

        match act {
            ActionKind::PostAnte => {
                pot += ev.amount;
                if seat == hero_seat && ev.street == 0 {
                    hero_inv_preflop += ev.amount;
                }
            }
            ActionKind::PostSb => {
                pot += ev.amount;
                if sb_seat == 0xFF {
                    sb_seat = seat;
                }
                if seat == hero_seat {
                    hero_inv_excl_ante += ev.amount;
                    if ev.street == 0 {
                        hero_inv_preflop += ev.amount;
                    }
                }
            }
            ActionKind::PostBb => {
                pot += ev.amount;
                if bb_seat == 0xFF {
                    bb_seat = seat;
                }
                if seat == hero_seat {
                    hero_inv_excl_ante += ev.amount;
                    if ev.street == 0 {
                        hero_inv_preflop += ev.amount;
                    }
                }
            }
            ActionKind::PostDead | ActionKind::PostStraddle | ActionKind::PostAutoAllin => {
                pot += ev.amount;
                if seat == hero_seat {
                    hero_inv_excl_ante += ev.amount;
                    if ev.street == 0 {
                        hero_inv_preflop += ev.amount;
                    }
                }
            }
            ActionKind::Call => {
                pot += ev.amount;
                if ev.street == 0 {
                    pf_nonfold_seats_mask |= seat_bit;
                    if pf_raises == 0 {
                        pf_limps = pf_limps.saturating_add(1);
                    }
                }
                if seat == hero_seat {
                    hero_inv_excl_ante += ev.amount;
                    if ev.street == 0 {
                        hero_inv_preflop += ev.amount;
                    }
                }
            }
            ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => {
                pot += ev.amount;
                if ev.street == 0 {
                    pf_nonfold_seats_mask |= seat_bit;
                    if (act != ActionKind::AllIn || (ev.flags & ev_flags::IS_AGGRESSIVE) != 0)
                        && (ev.flags & ev_flags::INCOMPLETE_ALLIN) == 0
                    {
                        pf_raises = pf_raises.saturating_add(1);
                    }
                }
                if seat == hero_seat {
                    hero_inv_excl_ante += ev.amount;
                    if ev.street == 0 {
                        hero_inv_preflop += ev.amount;
                    }
                }
            }
            ActionKind::Check => {
                if ev.street == 0 {
                    pf_nonfold_seats_mask |= seat_bit;
                }
            }
            ActionKind::Fold => {
                if ev.street == 0 {
                    pf_folded_mask |= seat_bit;
                    if seat == hero_seat {
                        hero_folded_pf = true;
                    }
                }
                if seat == hero_seat && ev.street < hero_folded_street {
                    hero_folded_street = ev.street;
                }
            }
            ActionKind::UncalledReturn => {
                pot = (pot - ev.amount).max(0);
                if seat == hero_seat {
                    hero_inv_excl_ante -= ev.amount;
                    if ev.street == 0 {
                        hero_inv_preflop -= ev.amount;
                    }
                }
            }
            ActionKind::Collect | ActionKind::CashOut => {
                if first_collect_pot == 0 && ev.pot_before > 0 {
                    first_collect_pot = ev.pot_before;
                }
            }
            _ => {}
        }
    }

    let hero_bit = if hero_seat < 16 { 1u16 << hero_seat } else { 0 };
    if hero_seat < 16 && player.starting_stack > 0 && (seen_stack_mask & hero_bit) == 0 {
        table_stack_sum += player.starting_stack as i128;
        table_stack_cnt += 1;
    }
    let avg_table_stack_units = if table_stack_cnt > 0 {
        table_stack_sum as f64 / table_stack_cnt as f64
    } else {
        player.starting_stack.max(0) as f64
    };
    let hero_strict_allin_pf = (pf_allin_mask & hero_bit) != 0
        || (!hero_folded_pf
            && player.starting_stack > 0
            && (player.starting_stack - hero_inv_preflop) <= 0);
    if hero_strict_allin_pf {
        pf_allin_mask |= hero_bit;
    }
    let nonfolded_pf_count = hand
        .n_players
        .saturating_sub(pf_folded_mask.count_ones() as u8);
    let pf_allin_nonfolded = (pf_allin_mask & !pf_folded_mask).count_ones() as u8;
    let active_players_at_flop = nonfolded_pf_count.saturating_sub(pf_allin_nonfolded);
    let any_pf_strict_allin = pf_allin_nonfolded > 0 || hero_strict_allin_pf;

    let final_pot_units = pot.max(first_collect_pot);
    let pot_bb = final_pot_units.max(0) as f64 / bb;
    let invested_bb = hero_inv_excl_ante.max(0) as f64 / bb;

    let saw_flop = saw_flop_flag || (hand.board_lens[0] >= 3 && !hero_folded_pf);
    let strength_slot = hand_strength_street.and_then(|hs_street| {
        let saw_turn = saw_flop
            && hand.board_lens[0] >= 4
            && ((player.preflop_flags & pf_flags::SAW_TURN) != 0 || hero_folded_street > 1);
        let saw_river = saw_turn
            && hand.board_lens[0] >= 5
            && ((player.preflop_flags & pf_flags::SAW_RIVER) != 0 || hero_folded_street > 2);
        let target_street = match hs_street {
            HandStrengthStreet::Last => {
                if saw_river {
                    Some(pd_model::Street::River)
                } else if saw_turn {
                    Some(pd_model::Street::Turn)
                } else if saw_flop {
                    Some(pd_model::Street::Flop)
                } else {
                    None
                }
            }
            HandStrengthStreet::Flop => saw_flop.then_some(pd_model::Street::Flop),
            HandStrengthStreet::Turn => saw_turn.then_some(pd_model::Street::Turn),
            HandStrengthStreet::River => saw_river.then_some(pd_model::Street::River),
        };
        target_street
            .and_then(|st| crate::distributions::resolve_postflop_strength_slot(hand, player, st))
    });
    // Strict preflop all-in definition:
    // - Requires `saw_flop` (excludes uncalled preflop shoves!).
    // - Uses strict all-in only (never `H2n15Bb`!).
    // - Captures hero strict all-in preflop AND hero covering all short-stack all-ins (`active_players_at_flop <= 1`).
    // - Excludes multiway postflop play with >= 2 active players behind (e.g. `coinpoker#6528350023`).
    let allin_pf = saw_flop
        && (any_pf_strict_allin || (!has_postflop_decision && hand.board_lens[0] >= 5))
        && (hero_strict_allin_pf || active_players_at_flop <= 1);
    let postflop_saw_flop = saw_flop && !allin_pf;
    let wwsf_won = postflop_saw_flop
        && ((player.preflop_flags & (pf_flags::WWSF_WON | pf_flags::WON_ANY_POT)) != 0);

    let players_on_flop = if saw_flop {
        if flop_players_from_ev >= 2 {
            flop_players_from_ev
        } else {
            nonfolded_pf_count.max(2)
        }
    } else {
        0
    };

    // BvB detection: hero is SB or BB, and every non-blind seat folded preflop (no non-blind voluntary action)
    let hero_is_blind = hero_pos_u8 == Position::Sb as u8 || hero_pos_u8 == Position::Bb as u8;
    let blinds_mask = (if sb_seat < 16 { 1u16 << sb_seat } else { 0 })
        | (if bb_seat < 16 { 1u16 << bb_seat } else { 0 });
    let is_bvb = hero_is_blind
        && blinds_mask.count_ones() == 2
        && (pf_nonfold_seats_mask & !blinds_mask) == 0
        && (pf_nonfold_seats_mask & blinds_mask) != 0;

    let pot_type = if pf_raises == 0 {
        if pf_limps > 0 {
            PotTypeFilter::Limped
        } else {
            PotTypeFilter::Unopened
        }
    } else if pf_raises == 1 {
        PotTypeFilter::Srp
    } else if pf_raises == 2 {
        PotTypeFilter::ThreeBet
    } else {
        PotTypeFilter::FourBetPlus
    };

    let stack_units = match stack_basis {
        PotReportStackBasis::Own => player.starting_stack,
        PotReportStackBasis::Effective => {
            if hero_first_eff_stack > 0 {
                hero_first_eff_stack
            } else if max_other_stack > 0 {
                player.starting_stack.min(max_other_stack)
            } else {
                player.starting_stack
            }
        }
    };
    let stack_bb = stack_units.max(0) as f64 / bb;

    let postflop_net_bb = if postflop_saw_flop {
        (player.net_units + hero_inv_preflop) as f64 / bb
    } else {
        0.0
    };

    // Canonical quick filters in exact integer Units (zero float drift):
    let bb_u = hand.bb_units.max(1) as i128;
    let abs_net_u = (player.net_units as i128).abs();
    let mut stas_mask = 0u8;
    if !allin_pf && saw_flop && abs_net_u >= 2 * bb_u && abs_net_u <= 13 * bb_u {
        stas_mask |= StasFilterTag::Net2To13.bit();
    }
    if !allin_pf && saw_flop && abs_net_u >= 13 * bb_u && abs_net_u <= 30 * bb_u {
        stas_mask |= StasFilterTag::Net13To30.bit();
    }
    if !allin_pf && abs_net_u > 30 * bb_u {
        stas_mask |= StasFilterTag::NetGt30.bit();
    }
    if !allin_pf && saw_flop && players_on_flop == 3 {
        stas_mask |= StasFilterTag::Way3Flop.bit();
    }
    if allin_pf {
        stas_mask |= StasFilterTag::AllinPf.bit();
    }
    if busted {
        stas_mask |= StasFilterTag::Bust.bit();
    }

    let br_stage_u8 = hand.battle_royale_stage().map_or(0, |s| s as u8);
    let n_players = hand.n_players;

    AnalyzedHand {
        hand_uid: hand.hand_uid,
        hero_pos_u8,
        net_bb,
        net_units: player.net_units,
        ev_bb,
        postflop_net_bb,
        pot_bb,
        pot_units: final_pot_units,
        invested_bb,
        stack_bb,
        avg_table_stack_units,
        pot_type,
        is_cash: !is_tourney,
        currency: hand.currency,
        is_bvb,
        players_on_flop,
        allin_preflop: allin_pf,
        saw_flop,
        went_to_sd,
        vpip,
        pfr,
        wwsf_won,
        busted,
        stas_mask,
        br_stage_u8,
        n_players,
        strength_slot,
    }
}

fn format_card_bytes(raw: &[u8]) -> Vec<String> {
    raw.iter()
        .copied()
        .map(Card)
        .filter(|c| c.is_valid())
        .map(|c| c.to_string())
        .collect()
}

fn currency_code_str(raw: u8) -> &'static str {
    match Currency::from_u8(raw) {
        Currency::Chips => "chips",
        Currency::Usd => "USD",
        Currency::Eur => "EUR",
        Currency::Gbp => "GBP",
        Currency::Usdt => "USDT",
        Currency::Cny => "CNY",
        Currency::Cad => "CAD",
        Currency::Brl => "BRL",
        Currency::Rub => "RUB",
        Currency::Other => "USD",
    }
}

fn make_top_hand(hand: &HandRec, player: &PlayerHandRec, a: &AnalyzedHand) -> PotTopHand {
    let hole_len = (player.hole_len as usize).min(player.hole_cards.len());
    let board_len = (hand.board_lens[0] as usize).min(5);
    let is_tourn = GameFormat::from_u8(hand.format).is_tournament();
    let bi_known = is_tourn && hand.buyin_is_known();
    PotTopHand {
        hand_uid: hand.hand_uid,
        player_id: player.player_id,
        seat_idx: player.seat_idx,
        timestamp_utc: hand.timestamp_utc,
        position: Position::from_u8(a.hero_pos_u8).as_str().to_string(),
        hole_cards: format_card_bytes(&player.hole_cards[..hole_len]),
        board: format_card_bytes(&hand.boards[..board_len]),
        pot_bb: round2(a.pot_bb),
        net_bb: round2(a.net_bb),
        ev_bb: round2(a.ev_bb),
        postflop_net_bb: round2(a.postflop_net_bb),
        invested_bb: round2(a.invested_bb),
        stack_bb: round2(a.stack_bb),
        pot_type: if a.is_bvb && a.pot_type == PotTypeFilter::Srp {
            "BvB SRP".to_string()
        } else {
            a.pot_type.label().to_string()
        },
        players_on_flop: a.players_on_flop,
        allin_preflop: a.allin_preflop,
        went_to_sd: a.went_to_sd,
        busted: a.busted,
        bb_units: hand.bb_units,
        sb_units: hand.sb_units,
        ante_units: hand.ante_units,
        net_units: a.net_units,
        pot_units: a.pot_units,
        currency: if is_tourn {
            "chips".to_string()
        } else {
            currency_code_str(hand.currency).to_string()
        },
        buyin_cents: if bi_known { hand.buyin_cents } else { 0 },
        buyin_usd_cents: if bi_known { hand.buyin_usd_cents() } else { 0 },
        buyin_currency: if bi_known {
            currency_code_str(hand.buyin_currency).to_string()
        } else {
            String::new()
        },
        buyin_known: bi_known,
        room_id: hand.room_id,
        game_format: hand.format,
    }
}

// ============================================================================
// Worker Aggregation State
// ============================================================================

const POS_ORDER: [Position; 10] = [
    Position::Ep,
    Position::Utg,
    Position::Utg1,
    Position::Utg2,
    Position::Lj,
    Position::Hj,
    Position::Co,
    Position::Btn,
    Position::Sb,
    Position::Bb,
];

const POT_TYPE_ROWS: [(&str, &str); 9] = [
    ("srp_hu", "SRP HU (2 игрока)"),
    ("srp_mw", "SRP Multiway (3+)"),
    ("three_bet_hu", "3-Bet HU"),
    ("three_bet_mw", "3-Bet Multiway (3+)"),
    ("four_bet_plus", "4-Bet+ банк"),
    ("bvb", "BvB (SB vs BB)"),
    ("limped", "Лимп-банк"),
    ("multiway_all", "Все Multiway (3+ на флопе)"),
    ("preflop_only", "Без флопа (закончилось префлоп)"),
];

pub const MAX_CACHED_POT_HANDS: usize = 1_000_000;

const CACHE_FLAG_SAW_FLOP: u8 = 1 << 0;
const CACHE_FLAG_ALLIN_PF: u8 = 1 << 1;
const CACHE_FLAG_IS_BVB: u8 = 1 << 2;
const CACHE_FLAG_WENT_TO_SD: u8 = 1 << 3;
const CACHE_FLAG_BUSTED: u8 = 1 << 4;

#[inline]
fn pot_type_to_u8(pt: PotTypeFilter) -> u8 {
    match pt {
        PotTypeFilter::Unopened => 0,
        PotTypeFilter::Limped => 1,
        PotTypeFilter::Srp => 2,
        PotTypeFilter::ThreeBet => 3,
        PotTypeFilter::FourBetPlus => 4,
        PotTypeFilter::Bvb => 5,
    }
}

#[inline]
fn pot_type_from_u8(v: u8) -> PotTypeFilter {
    match v {
        0 => PotTypeFilter::Unopened,
        1 => PotTypeFilter::Limped,
        2 => PotTypeFilter::Srp,
        3 => PotTypeFilter::ThreeBet,
        4 => PotTypeFilter::FourBetPlus,
        _ => PotTypeFilter::Bvb,
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CachedPotHand {
    pub seg_idx: u32,
    pub hand_local_idx: u32,
    pub hand_uid: u64,
    pub player_id: u64,
    pub timestamp_utc: i64,
    pub net_units: i64,
    pub pot_units: i64,
    pub net_bb: f64,
    pub ev_bb: f64,
    pub postflop_net_bb: f64,
    pub pot_bb: f64,
    pub invested_bb: f64,
    pub stack_bb: f64,
    pub seat_idx: u8,
    pub hero_pos_u8: u8,
    pub pot_type_u8: u8,
    pub players_on_flop: u8,
    pub stas_mask: u8,
    pub br_stage_u8: u8,
    pub n_players: u8,
    pub flags: u8,
    pub hole_len: u8,
    pub strength_slot: Option<u8>,
    pub hole_cards: [u8; 6],
}

#[derive(Clone, Debug)]
pub struct CachedPotHandIndex {
    pub hands: Vec<CachedPotHand>,
}

const MAX_EDGE_BUCKETS: usize = 13;

struct ReportState {
    scanned: u64,
    matched: u64,
    collect_index: bool,
    index_overflowed: bool,
    summary_from_by_pos: bool,
    has_strength_updates: bool,
    n_stack_buckets: usize,
    n_pot_buckets: usize,
    local_cache_quota: usize,
    cached_hands: Vec<CachedPotHand>,
    mtt_stubs: Vec<MttHandStub>,
    summary: BucketAcc,
    by_pos: Box<[BucketAcc; 12]>, // len 12, indexed by Position as u8 (0..=11)
    by_stack: Box<[BucketAcc; MAX_EDGE_BUCKETS]>,
    by_pot: Box<[BucketAcc; MAX_EDGE_BUCKETS]>,
    by_pot_type: Box<[BucketAcc; 9]>, // len 9
    by_stas: Box<[BucketAcc; 6]>,     // len 6
    by_hand_strength: Box<[BucketAcc; crate::distributions::H2N_STRENGTH_SLOTS]>,
    by_br_stage: Box<[BucketAcc; 11]>, // len 11 (rush, mystery_ft, flipout, mystery_ft_9..mystery_ft_2)
    hand_strength_unknown: BucketAcc,
    top_won: TopHandBuf,
    top_lost: TopHandBuf,
    largest_pots: TopHandBuf,
    biggest_ev_diff: TopHandBuf,
}

impl ReportState {
    fn new_boxed(n_stack_buckets: usize, n_pot_buckets: usize, collect_index: bool) -> Box<Self> {
        Self::new_boxed_with_summary(n_stack_buckets, n_pot_buckets, collect_index, false)
    }

    fn new_boxed_with_summary(
        n_stack_buckets: usize,
        n_pot_buckets: usize,
        collect_index: bool,
        summary_from_by_pos: bool,
    ) -> Box<Self> {
        Box::new(Self {
            scanned: 0,
            matched: 0,
            collect_index,
            index_overflowed: false,
            summary_from_by_pos,
            has_strength_updates: false,
            n_stack_buckets: n_stack_buckets.min(MAX_EDGE_BUCKETS),
            n_pot_buckets: n_pot_buckets.min(MAX_EDGE_BUCKETS),
            local_cache_quota: 0,
            cached_hands: Vec::new(),
            mtt_stubs: Vec::new(),
            summary: BucketAcc::new(),
            by_pos: Box::new(std::array::from_fn(|_| BucketAcc::new())),
            by_stack: Box::new(std::array::from_fn(|_| BucketAcc::new())),
            by_pot: Box::new(std::array::from_fn(|_| BucketAcc::new())),
            by_pot_type: Box::new(std::array::from_fn(|_| BucketAcc::new())),
            by_stas: Box::new(std::array::from_fn(|_| BucketAcc::new())),
            by_hand_strength: Box::new(std::array::from_fn(|_| BucketAcc::new())),
            by_br_stage: Box::new(std::array::from_fn(|_| BucketAcc::new())),
            hand_strength_unknown: BucketAcc::new(),
            top_won: TopHandBuf::new(),
            top_lost: TopHandBuf::new(),
            largest_pots: TopHandBuf::new(),
            biggest_ev_diff: TopHandBuf::new(),
        })
    }

    fn merge(&mut self, mut other: Box<Self>, sample_cap: usize, top_cap: usize) {
        self.scanned += other.scanned;
        self.matched += other.matched;
        if !other.mtt_stubs.is_empty() {
            self.mtt_stubs.append(&mut other.mtt_stubs);
        }
        if self.collect_index {
            if self.index_overflowed || other.index_overflowed {
                self.index_overflowed = true;
                if !self.cached_hands.is_empty() {
                    self.cached_hands.clear();
                    self.cached_hands.shrink_to_fit();
                }
            } else if self.cached_hands.len().saturating_add(other.cached_hands.len()) > MAX_CACHED_POT_HANDS {
                self.index_overflowed = true;
                self.cached_hands.clear();
                self.cached_hands.shrink_to_fit();
            } else if !other.cached_hands.is_empty() {
                self.cached_hands.append(&mut other.cached_hands);
            }
        }
        if other.matched == 0 {
            if other.has_strength_updates {
                self.has_strength_updates = true;
                for (a, b) in self
                    .by_hand_strength
                    .iter_mut()
                    .zip(other.by_hand_strength.into_iter())
                {
                    a.merge(b, sample_cap);
                }
                self.hand_strength_unknown
                    .merge(other.hand_strength_unknown, sample_cap);
            }
            return;
        }
        self.has_strength_updates |= other.has_strength_updates;
        if !self.summary_from_by_pos {
            self.summary.merge(other.summary, sample_cap);
        }
        for (a, b) in self.by_pos.iter_mut().zip(other.by_pos.into_iter()) {
            a.merge(b, sample_cap);
        }
        for (a, b) in self.by_stack[..self.n_stack_buckets]
            .iter_mut()
            .zip(other.by_stack.into_iter().take(self.n_stack_buckets))
        {
            a.merge(b, sample_cap);
        }
        for (a, b) in self.by_pot[..self.n_pot_buckets]
            .iter_mut()
            .zip(other.by_pot.into_iter().take(self.n_pot_buckets))
        {
            a.merge(b, sample_cap);
        }
        for (a, b) in self.by_pot_type.iter_mut().zip(other.by_pot_type.into_iter()) {
            a.merge(b, sample_cap);
        }
        for (a, b) in self.by_stas.iter_mut().zip(other.by_stas.into_iter()) {
            a.merge(b, sample_cap);
        }
        for (a, b) in self
            .by_hand_strength
            .iter_mut()
            .zip(other.by_hand_strength.into_iter())
        {
            a.merge(b, sample_cap);
        }
        for (a, b) in self.by_br_stage.iter_mut().zip(other.by_br_stage.into_iter()) {
            a.merge(b, sample_cap);
        }
        self.hand_strength_unknown
            .merge(other.hand_strength_unknown, sample_cap);
        if top_cap > 0 {
            self.top_won
                .merge(other.top_won, top_cap, cmp_won, |h| h.net_bb);
            self.top_lost
                .merge(other.top_lost, top_cap, cmp_lost, |h| -h.net_bb);
            self.largest_pots
                .merge(other.largest_pots, top_cap, cmp_largest_pot, |h| h.pot_bb);
            self.biggest_ev_diff.merge(
                other.biggest_ev_diff,
                top_cap,
                cmp_ev_diff,
                |h| (h.net_bb - h.ev_bb).abs(),
            );
        }
    }
}

fn sanitize_edges(raw: &[f64], fallback: &[f64]) -> Vec<f64> {
    let mut edges: Vec<f64> = raw
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0 && *v < 1_000_000.0)
        .collect();
    if edges.is_empty() {
        edges.extend_from_slice(fallback);
    }
    edges.sort_by(|a, b| a.total_cmp(b));
    edges.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    if edges.len() > 12 {
        edges.truncate(12);
    }
    edges
}

#[inline(always)]
fn find_edge_bucket(val: f64, edges: &[f64]) -> usize {
    let mut idx = 0usize;
    for &e in edges {
        idx += usize::from(val >= e);
    }
    idx
}

fn fmt_edge_num(v: f64) -> String {
    if (v - v.round()).abs() < 1e-6 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

fn edge_bucket_labels(edges: &[f64], unit: &str) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(edges.len() + 1);
    if edges.is_empty() {
        out.push(("all".to_string(), format!("Все ({unit})")));
        return out;
    }
    let first = fmt_edge_num(edges[0]);
    out.push((format!("lt_{first}"), format!("< {first} {unit}")));
    for w in edges.windows(2) {
        let lo = fmt_edge_num(w[0]);
        let hi = fmt_edge_num(w[1]);
        out.push((format!("{lo}_{hi}"), format!("{lo}–{hi} {unit}")));
    }
    let last = fmt_edge_num(*edges.last().unwrap());
    out.push((format!("ge_{last}"), format!("{last}+ {unit}")));
    out
}

#[inline]
fn passes_cheap_prefilter(hand: &HandRec, raw_rec: &PlayerHandRec, spec: &PotReportSpec) -> bool {
    let flags = raw_rec.preflop_flags;
    if spec.vpip_only && (flags & pf_flags::VPIP) == 0 {
        return false;
    }
    if !spec.went_to_sd.matches((flags & pf_flags::WENT_TO_SD) != 0) {
        return false;
    }
    // Note: SAW_FLOP pre-filter is exact for Exclude via `flags & SAW_FLOP`, and for Only via
    // checking both `SAW_FLOP` and `board_lens[0] < 3` (since `saw_flop = saw_flop_flag || (board >= 3 && !folded_pf)`).
    if spec.saw_flop == TriFilter::Exclude && (flags & pf_flags::SAW_FLOP) != 0 {
        return false;
    }
    if (spec.saw_flop == TriFilter::Only || spec.flop_players != FlopPlayersFilter::Any)
        && (flags & pf_flags::SAW_FLOP) == 0
        && hand.board_lens[0] < 3
    {
        return false;
    }
    if spec.busted_only {
        if !GameFormat::from_u8(hand.format).is_tournament()
            || (raw_rec.starting_stack + raw_rec.net_units) > 100
        {
            return false;
        }
    }
    if (spec.min_stage_x.is_some() || spec.max_stage_x.is_some())
        && !GameFormat::from_u8(hand.format).is_tournament()
    {
        return false;
    }
    if spec.stas_tags.len() == 1 {
        let bb_u = hand.bb_units.max(1) as i128;
        let abs_net_u = (raw_rec.net_units as i128).abs();
        let no_flop = (flags & pf_flags::SAW_FLOP) == 0 && hand.board_lens[0] < 3;
        match spec.stas_tags[0] {
            StasFilterTag::Bust => {
                if !GameFormat::from_u8(hand.format).is_tournament()
                    || (raw_rec.starting_stack + raw_rec.net_units) > 100
                {
                    return false;
                }
            }
            StasFilterTag::NetGt30 => {
                if abs_net_u <= 30 * bb_u {
                    return false;
                }
            }
            StasFilterTag::Net2To13 => {
                if no_flop || abs_net_u < 2 * bb_u || abs_net_u > 13 * bb_u {
                    return false;
                }
            }
            StasFilterTag::Net13To30 => {
                if no_flop || abs_net_u < 13 * bb_u || abs_net_u > 30 * bb_u {
                    return false;
                }
            }
            StasFilterTag::Way3Flop => {
                if no_flop || hand.n_players < 3 {
                    return false;
                }
            }
            StasFilterTag::AllinPf => {
                if no_flop {
                    return false;
                }
            }
        }
    }
    if spec.net_scope == NetThresholdScope::WholeHand {
        let bb = hand.bb_units.max(1) as f64;
        let net_bb = raw_rec.net_units as f64 / bb;
        if let Some(min_w) = spec.min_won_bb {
            if net_bb < min_w {
                return false;
            }
        }
        if let Some(min_l) = spec.min_lost_bb {
            if net_bb > -min_l.abs() {
                return false;
            }
        }
        if let Some(min_abs) = spec.min_abs_net_bb {
            if net_bb.abs() < min_abs.abs() {
                return false;
            }
        }
    }
    if spec.stack_basis == PotReportStackBasis::Own {
        let bb = hand.bb_units.max(1) as f64;
        let own_bb = raw_rec.starting_stack as f64 / bb;
        if let Some(lo) = spec.min_stack_bb {
            if own_bb < lo {
                return false;
            }
        }
        if let Some(hi) = spec.max_stack_bb {
            if own_bb > hi {
                return false;
            }
        }
    }
    true
}

#[inline]
fn passes_full_spec(a: &AnalyzedHand, spec: &PotReportSpec, required_stas_mask: u8) -> bool {
    if !spec.saw_flop.matches(a.saw_flop) {
        return false;
    }
    if !spec.allin_preflop.matches(a.allin_preflop) {
        return false;
    }
    if !spec.went_to_sd.matches(a.went_to_sd) {
        return false;
    }
    if spec.vpip_only && !a.vpip {
        return false;
    }
    if spec.busted_only && !a.busted {
        return false;
    }
    match spec.flop_players {
        FlopPlayersFilter::Any => {}
        FlopPlayersFilter::Hu => {
            if !a.saw_flop || a.players_on_flop != 2 {
                return false;
            }
        }
        FlopPlayersFilter::ThreeWay => {
            if !a.saw_flop || a.players_on_flop != 3 {
                return false;
            }
        }
        FlopPlayersFilter::Multiway => {
            if !a.saw_flop || a.players_on_flop < 3 {
                return false;
            }
        }
    }
    if !spec.pot_types.is_empty() {
        let matched_pt = spec.pot_types.iter().any(|&pt| match pt {
            PotTypeFilter::Bvb => a.is_bvb,
            other => a.pot_type == other,
        });
        if !matched_pt {
            return false;
        }
    }
    if required_stas_mask != 0 && (a.stas_mask & required_stas_mask) == 0 {
        return false;
    }
    if let Some(lo) = spec.min_stack_bb {
        if a.stack_bb < lo {
            return false;
        }
    }
    if let Some(hi) = spec.max_stack_bb {
        if a.stack_bb > hi {
            return false;
        }
    }
    if let Some(lo) = spec.min_pot_bb {
        if a.pot_bb < lo {
            return false;
        }
    }
    if let Some(hi) = spec.max_pot_bb {
        if a.pot_bb > hi {
            return false;
        }
    }
    if let Some(lo) = spec.min_invested_bb {
        if a.invested_bb < lo {
            return false;
        }
    }
    if let Some(hi) = spec.max_invested_bb {
        if a.invested_bb > hi {
            return false;
        }
    }
    let metric_net = match spec.net_scope {
        NetThresholdScope::WholeHand => a.net_bb,
        NetThresholdScope::Postflop => {
            if (!a.saw_flop || a.allin_preflop)
                && (spec.min_won_bb.is_some()
                    || spec.min_lost_bb.is_some()
                    || spec.min_abs_net_bb.is_some())
            {
                return false;
            }
            a.postflop_net_bb
        }
    };
    if let Some(min_w) = spec.min_won_bb {
        if metric_net < min_w {
            return false;
        }
    }
    if let Some(min_l) = spec.min_lost_bb {
        if metric_net > -min_l.abs() {
            return false;
        }
    }
    if let Some(min_abs) = spec.min_abs_net_bb {
        if metric_net.abs() < min_abs.abs() {
            return false;
        }
    }
    true
}

struct SpotStatRuntime {
    batch: crate::vm::CompiledBatch,
    empty_filter: crate::query::CompiledFilter,
    match_opp: bool,
}

impl SpotStatRuntime {
    fn compile(
        spec: Option<&crate::custom_spec::PlainBuilderSpec>,
        match_mode: Option<&str>,
        allin_mode: AllInMode,
    ) -> Result<Option<Self>> {
        let Some(ps) = spec else {
            return Ok(None);
        };
        let def = crate::custom_spec::build_plain_stat_from_spec(ps)?;
        let batch = crate::vm::CompiledBatch::compile(&[def]);
        let mut qf = QueryFilter::default();
        qf.allin_mode = allin_mode;
        let empty_filter = qf.compile(&Subject::AllPlayers);
        let match_opp = match_mode
            .map(|s| s.trim().eq_ignore_ascii_case("opp"))
            .unwrap_or(false);
        Ok(Some(Self {
            batch,
            empty_filter,
            match_opp,
        }))
    }

    #[inline]
    fn matches(
        &self,
        hand: &HandRec,
        rec: &PlayerHandRec,
        events: &[EventV2Rec],
        scratch: &mut crate::vm::HandScratch,
    ) -> bool {
        let mut fired = [0u32; 1];
        let mut accs = [crate::vm::StatAccumulator::default(); 1];
        self.batch.eval_hand_into(
            hand,
            rec,
            events,
            &self.empty_filter,
            scratch,
            &mut fired,
            1,
            &mut accs,
        );
        if self.match_opp {
            accs[0].opps > 0
        } else {
            accs[0].actions > 0
        }
    }
}

#[inline]
fn passes_spot_stat(
    spot_rt: Option<&SpotStatRuntime>,
    spot_scratch: &mut Option<crate::vm::HandScratch>,
    hand: &HandRec,
    rec: &PlayerHandRec,
    events: &[EventV2Rec],
) -> bool {
    let Some(rt) = spot_rt else {
        return true;
    };
    let scratch = spot_scratch.get_or_insert_with(crate::vm::HandScratch::new);
    rt.matches(hand, rec, events, scratch)
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn record_matched_hand(
    st: &mut ReportState,
    total_cached_hands: &AtomicUsize,
    seg_idx: u32,
    hand: &HandRec,
    player: &PlayerHandRec,
    a: &AnalyzedHand,
    spec: &PotReportSpec,
    stack_edges: &[f64],
    pot_edges: &[f64],
    sample_cap: usize,
    top_cap: usize,
) {
    st.matched += 1;
    if st.collect_index && !st.index_overflowed {
        let can_push = if st.local_cache_quota > 0 {
            st.local_cache_quota -= 1;
            true
        } else if st.cached_hands.len() >= MAX_CACHED_POT_HANDS
            || total_cached_hands.load(AtomicOrdering::Relaxed) >= MAX_CACHED_POT_HANDS
        {
            false
        } else {
            const BATCH: usize = 4_096;
            let prev = total_cached_hands.fetch_add(BATCH, AtomicOrdering::Relaxed);
            if prev >= MAX_CACHED_POT_HANDS {
                false
            } else {
                let avail = (MAX_CACHED_POT_HANDS - prev).min(BATCH);
                st.local_cache_quota = avail - 1;
                true
            }
        };
        if !can_push {
            st.index_overflowed = true;
            st.cached_hands.clear();
            st.cached_hands.shrink_to_fit();
        } else {
            let mut flags = 0u8;
            if a.saw_flop {
                flags |= CACHE_FLAG_SAW_FLOP;
            }
            if a.allin_preflop {
                flags |= CACHE_FLAG_ALLIN_PF;
            }
            if a.is_bvb {
                flags |= CACHE_FLAG_IS_BVB;
            }
            if a.went_to_sd {
                flags |= CACHE_FLAG_WENT_TO_SD;
            }
            if a.busted {
                flags |= CACHE_FLAG_BUSTED;
            }
            st.cached_hands.push(CachedPotHand {
                seg_idx,
                hand_local_idx: player.hand_local_idx,
                hand_uid: hand.hand_uid,
                player_id: player.player_id,
                timestamp_utc: hand.timestamp_utc,
                net_units: a.net_units,
                pot_units: a.pot_units,
                net_bb: a.net_bb,
                ev_bb: a.ev_bb,
                postflop_net_bb: a.postflop_net_bb,
                pot_bb: a.pot_bb,
                invested_bb: a.invested_bb,
                stack_bb: a.stack_bb,
                seat_idx: player.seat_idx,
                hero_pos_u8: a.hero_pos_u8,
                pot_type_u8: pot_type_to_u8(a.pot_type),
                players_on_flop: a.players_on_flop,
                stas_mask: a.stas_mask,
                br_stage_u8: a.br_stage_u8,
                n_players: a.n_players,
                flags,
                hole_len: player.hole_len,
                strength_slot: a.strength_slot,
                hole_cards: player.hole_cards,
            });
        }
    }
    let delta = BucketSeatDelta::from_analyzed(a);
    if !st.summary_from_by_pos {
        st.summary.add_delta(&delta, sample_cap);
    }

    if spec.sections.by_position {
        let p_idx = if (a.hero_pos_u8 as usize) < st.by_pos.len() {
            a.hero_pos_u8 as usize
        } else {
            0
        };
        st.by_pos[p_idx].add_delta(&delta, sample_cap);
    }
    if spec.sections.by_stack {
        let s_idx = find_edge_bucket(a.stack_bb, stack_edges);
        if s_idx < st.n_stack_buckets {
            st.by_stack[s_idx].add_delta(&delta, sample_cap);
        }
    }
    if spec.sections.by_pot_size {
        let p_idx = find_edge_bucket(a.pot_bb, pot_edges);
        if p_idx < st.n_pot_buckets {
            st.by_pot[p_idx].add_delta(&delta, sample_cap);
        }
    }
    if spec.sections.by_pot_type {
        if !a.saw_flop {
            st.by_pot_type[8].add_delta(&delta, sample_cap);
        } else {
            let is_mw = a.players_on_flop >= 3;
            match a.pot_type {
                PotTypeFilter::Srp => {
                    st.by_pot_type[if is_mw { 1 } else { 0 }].add_delta(&delta, sample_cap);
                }
                PotTypeFilter::ThreeBet => {
                    st.by_pot_type[if is_mw { 3 } else { 2 }].add_delta(&delta, sample_cap);
                }
                PotTypeFilter::FourBetPlus => {
                    st.by_pot_type[4].add_delta(&delta, sample_cap);
                }
                PotTypeFilter::Limped | PotTypeFilter::Unopened => {
                    st.by_pot_type[6].add_delta(&delta, sample_cap);
                }
                PotTypeFilter::Bvb => {}
            }
            if is_mw {
                st.by_pot_type[7].add_delta(&delta, sample_cap);
            }
        }
        if a.is_bvb {
            st.by_pot_type[5].add_delta(&delta, sample_cap);
        }
    }
    if spec.sections.by_stas_filters && a.stas_mask != 0 {
        let mut m = a.stas_mask & 0x3F;
        while m != 0 {
            let i = m.trailing_zeros() as usize;
            st.by_stas[i].add_delta(&delta, sample_cap);
            m &= m - 1;
        }
    }
    if spec.sections.by_hand_strength {
        if let Some(slot) = a
            .strength_slot
            .filter(|&s| (s as usize) < st.by_hand_strength.len())
        {
            st.by_hand_strength[slot as usize].add_delta(&delta, sample_cap);
        } else {
            st.hand_strength_unknown.add_delta(&delta, sample_cap);
        }
    }
    if spec.sections.by_br_stage && a.br_stage_u8 != 0 {
        match a.br_stage_u8 {
            1 => st.by_br_stage[0].add_delta(&delta, sample_cap),
            2 => st.by_br_stage[2].add_delta(&delta, sample_cap),
            3 => {
                st.by_br_stage[1].add_delta(&delta, sample_cap);
                if (2..=9).contains(&a.n_players) {
                    let idx = 3 + (9 - a.n_players) as usize;
                    st.by_br_stage[idx].add_delta(&delta, sample_cap);
                }
            }
            _ => {}
        }
    }
    if spec.sections.top_hands && top_cap > 0 {
        let mut cached_top: Option<PotTopHand> = None;
        let get_top = |slot: &mut Option<PotTopHand>| -> PotTopHand {
            slot.get_or_insert_with(|| make_top_hand(hand, player, a))
                .clone()
        };
        if a.net_bb > 0.01 && st.top_won.would_accept(a.net_bb) {
            let item = get_top(&mut cached_top);
            st.top_won.push(item, top_cap, cmp_won, |h| h.net_bb);
        } else if a.net_bb < -0.01 && st.top_lost.would_accept(-a.net_bb) {
            let item = get_top(&mut cached_top);
            st.top_lost.push(item, top_cap, cmp_lost, |h| -h.net_bb);
        }
        if a.pot_bb > 0.01 && st.largest_pots.would_accept(a.pot_bb) {
            let item = get_top(&mut cached_top);
            st.largest_pots
                .push(item, top_cap, cmp_largest_pot, |h| h.pot_bb);
        }
        let ev_diff = (a.net_bb - a.ev_bb).abs();
        if ev_diff >= 0.5 && st.biggest_ev_diff.would_accept(ev_diff) {
            let item = get_top(&mut cached_top);
            st.biggest_ev_diff
                .push(item, top_cap, cmp_ev_diff, |h| (h.net_bb - h.ev_bb).abs());
        }
    }
}

#[inline]
fn resolve_hand_events<'a>(
    seg: &'a pd_storage::SegmentReader,
    hand: &HandRec,
    hand_local_idx: u32,
    is_v2: bool,
    cur_blk: &mut Option<(usize, u64, usize)>,
    ev_buf: &'a mut Vec<EventV2Rec>,
) -> Result<&'a [EventV2Rec]> {
    if hand.event_count == 0 {
        return Ok(&[]);
    }
    if !is_v2 {
        return Ok(seg.hand_events(hand));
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

const ALL_PLAYERS_FLUSH_RECS: usize = 65_536;
const MTT_LATE_REG_THRESHOLD_BB: f64 = 65.0;
const MTT_BUST_TOL_UNITS: Units = 100;
const MTT_LOOKBACK_SECS: i64 = 48 * 3600;
const MTT_SAMPLE_HANDS_CAP: usize = 20;
const MTT_ALLOWED_FORMAT_MASK: u32 = (1u32 << (GameFormat::Mtt as u8))
    | (1u32 << (GameFormat::Pko as u8))
    | (1u32 << (GameFormat::MysteryBounty as u8));
const MTT_SELECTABLE_FORMAT_MASK: u32 = MTT_ALLOWED_FORMAT_MASK
    | (1u32 << (GameFormat::Satellite as u8))
    | (1u32 << (GameFormat::BattleRoyale as u8))
    | (1u32 << (GameFormat::Sng as u8));

#[inline]
fn pot_poll_cancel(flag: &AtomicBool, cancel: Option<&(dyn Fn() -> bool + Sync)>) -> bool {
    if flag.load(AtomicOrdering::Relaxed) {
        return true;
    }
    if cancel.is_some_and(|c| c()) {
        flag.store(true, AtomicOrdering::Relaxed);
        return true;
    }
    false
}

/// Compute the native Rust «Банки, позиции и стеки» + «Быстрые фильтры» report in a single
/// bounded-RAM parallel streaming pass over `db` (safe from 10K up to 500M+ hands).
const LARGE_EXPLICIT_MEMBER_THRESHOLD: usize = 2_048;
/// Preserve the >64-member OOM guard on `mtt_stubs` / `MttEntriesSummary` aggregation.
const MTT_STUBS_MEMBER_THRESHOLD: usize = 64;

enum ExplicitMemberMatcher {
    Unbounded(std::collections::HashSet<u64>),
    Windowed(std::collections::HashMap<u64, Vec<(Option<i64>, Option<i64>)>>),
}

impl ExplicitMemberMatcher {
    fn from_members(members: &[crate::AliasMember]) -> Self {
        if members
            .iter()
            .all(|m| m.min_timestamp_utc.is_none() && m.max_timestamp_utc.is_none())
        {
            Self::Unbounded(members.iter().map(|m| m.player_id).collect())
        } else {
            let mut map: std::collections::HashMap<u64, Vec<(Option<i64>, Option<i64>)>> =
                std::collections::HashMap::new();
            for m in members {
                map.entry(m.player_id)
                    .or_default()
                    .push((m.min_timestamp_utc, m.max_timestamp_utc));
            }
            Self::Windowed(map)
        }
    }

    #[inline]
    fn contains_player(&self, player_id: u64) -> bool {
        match self {
            Self::Unbounded(set) => set.contains(&player_id),
            Self::Windowed(map) => map.contains_key(&player_id),
        }
    }

    #[inline]
    fn matches(&self, player_id: u64, timestamp_utc: i64) -> bool {
        match self {
            Self::Unbounded(set) => set.contains(&player_id),
            Self::Windowed(map) => map.get(&player_id).is_some_and(|ranges| {
                ranges.iter().any(|&(lo, hi)| {
                    lo.is_none_or(|l| timestamp_utc >= l) && hi.is_none_or(|h| timestamp_utc <= h)
                })
            }),
        }
    }
}

pub fn compute_pot_report(
    db: &Database,
    subject: &Subject,
    subject_label: &str,
    spec: &PotReportSpec,
) -> Result<PotReportResult> {
    compute_pot_report_inner(db, subject, subject_label, spec, false, None, None)
        .map(|(res, _)| res)
}

/// Compute the report AND (when `matched <= MAX_CACHED_POT_HANDS`) capture a compact in-RAM
/// [`CachedPotHandIndex`] during the exact same single pass so subsequent row clicks, sorts,
/// and pagination serve in milliseconds without re-decompressing segments.
pub fn compute_pot_report_with_index(
    db: &Database,
    subject: &Subject,
    subject_label: &str,
    spec: &PotReportSpec,
    precomputed_mtt_entries: Option<Option<MttEntriesSummary>>,
) -> Result<(PotReportResult, Option<CachedPotHandIndex>)> {
    compute_pot_report_inner(
        db,
        subject,
        subject_label,
        spec,
        true,
        precomputed_mtt_entries,
        None,
    )
}

/// Cooperative-cancellation variant of [`compute_pot_report_with_index`], allowing superseded
/// UI/server requests (rapid quick-filter clicks) to abort cleanly before spawning extra work.
pub fn compute_pot_report_with_index_cancellable<F: Fn() -> bool + Sync>(
    db: &Database,
    subject: &Subject,
    subject_label: &str,
    spec: &PotReportSpec,
    precomputed_mtt_entries: Option<Option<MttEntriesSummary>>,
    is_cancelled: F,
) -> Result<(PotReportResult, Option<CachedPotHandIndex>)> {
    compute_pot_report_inner(
        db,
        subject,
        subject_label,
        spec,
        true,
        precomputed_mtt_entries,
        Some(&is_cancelled),
    )
}

#[inline(always)]
fn canonical_hero_position_raw(
    n_players: u8,
    hand_dead_sb: bool,
    raw_pos: u8,
    pf_flags_val: u64,
) -> u8 {
    if n_players == 2 && raw_pos == Position::Btn as u8 {
        return Position::Sb as u8;
    }
    if n_players <= 2 {
        return raw_pos;
    }
    let has_dead_sb = hand_dead_sb || (pf_flags_val & pf_flags::DEAD_SB_HAND) != 0;
    let m = if has_dead_sb {
        n_players.saturating_sub(2)
    } else {
        n_players.saturating_sub(3)
    };
    match (m, raw_pos) {
        (4, p) if p == Position::Utg as u8 => Position::Utg2 as u8,
        (5, p) if p == Position::Utg as u8 => Position::Utg1 as u8,
        (5, p) if p == Position::Utg1 as u8 => Position::Utg2 as u8,
        _ => raw_pos,
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn make_top_hand_from_hot(
    hand: &HandRec,
    player_id: u64,
    seat_idx: u8,
    hero_pos_u8: u8,
    pot_bb: f64,
    net_bb: f64,
    ev_bb: f64,
    postflop_net_bb: f64,
    invested_bb: f64,
    stack_bb: f64,
    pot_type: PotTypeFilter,
    is_bvb: bool,
    players_on_flop: u8,
    allin_preflop: bool,
    went_to_sd: bool,
    busted: bool,
    net_units: i64,
    pot_units: i64,
    is_tourney: bool,
) -> PotTopHand {
    let board_len = (hand.board_lens[0] as usize).min(5);
    let bi_known = is_tourney && hand.buyin_is_known();
    PotTopHand {
        hand_uid: hand.hand_uid,
        player_id,
        seat_idx,
        timestamp_utc: hand.timestamp_utc,
        position: Position::from_u8(hero_pos_u8).as_str().to_string(),
        hole_cards: Vec::new(),
        board: format_card_bytes(&hand.boards[..board_len]),
        pot_bb: round2(pot_bb),
        net_bb: round2(net_bb),
        ev_bb: round2(ev_bb),
        postflop_net_bb: round2(postflop_net_bb),
        invested_bb: round2(invested_bb),
        stack_bb: round2(stack_bb),
        pot_type: if is_bvb && pot_type == PotTypeFilter::Srp {
            "BvB SRP".to_string()
        } else {
            pot_type.label().to_string()
        },
        players_on_flop,
        allin_preflop,
        went_to_sd,
        busted,
        bb_units: hand.bb_units,
        sb_units: hand.sb_units,
        ante_units: hand.ante_units,
        net_units,
        pot_units,
        currency: if is_tourney {
            "chips".to_string()
        } else {
            currency_code_str(hand.currency).to_string()
        },
        buyin_cents: if bi_known { hand.buyin_cents } else { 0 },
        buyin_usd_cents: if bi_known { hand.buyin_usd_cents() } else { 0 },
        buyin_currency: if bi_known {
            currency_code_str(hand.buyin_currency).to_string()
        } else {
            String::new()
        },
        buyin_known: bi_known,
        room_id: hand.room_id,
        game_format: hand.format,
    }
}

/// Fused hand-outer / seat-inner direct accumulator for Pool Path A (`pot_meta.bin` +
/// `hand_seats_hot.bin`, `!collect_index && strength_street_opt.is_none() && !has_overlays`).
/// Computes all hand-level derived fields, bucket indices, and `pot_meta` decoding ONCE per hand
/// (6x less work), eliminates `PlayerHandRec` + `AnalyzedHand` construction and unused divisions,
/// and accumulates directly into branchless `ReportState` buckets with 0-diff parity.
/// Ultra-fast zero-Zstd Pool evaluator: reads `hand_seats_hot.bin` + `pot_meta.bin` sequentially
/// in hand order (`h_start..h_end`), hoists all hand-level pot/flop/BvB work ONCE per hand,
/// batches hand-constant buckets (`by_pot`, `by_br_stage`, `by_pot_type`, `hand_strength_unknown`,
/// `summary`) via stack-resident `BucketHandBatch`, and accumulates into `ReportState` with 0-diff parity.
///
/// When `strength_street_opt` is `Some(hs_street)`, every matched seat that cannot produce a known
/// postflop hand strength (`hole_len < 2`, `board_len < min_board`, or did not see target street)
/// is folded directly into `st.hand_strength_unknown` here; only the ~4-5% of seats with known
/// hole cards reaching the target street are classified by [`eval_hot_pot_meta_strength_scan`].
#[allow(clippy::too_many_arguments)]
fn eval_hot_pot_meta_hand_range(
    seg_idx: u32,
    seg: &SegmentReader,
    hands: &[HandRec],
    hot: &pd_storage::HandSeatsHotView<'_>,
    meta: &pot_meta_sidecar::PotMetaSegment,
    h_start: usize,
    h_end: usize,
    spec: &PotReportSpec,
    compiled_filter: &crate::query::CompiledFilter,
    large_matcher: Option<&ExplicitMemberMatcher>,
    stage_base: Option<&StageBaseStacks>,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
    req_pf_flags: u64,
    required_stas_mask: u8,
    allin_mode: AllInMode,
    strength_street_opt: Option<HandStrengthStreet>,
    stack_edges: &[f64],
    pot_edges: &[f64],
    sample_cap: usize,
    top_cap: usize,
    total_cached_hands: &AtomicUsize,
    cancel_flag: &AtomicBool,
    cancel: Option<&(dyn Fn() -> bool + Sync)>,
    st: &mut ReportState,
) -> Result<()> {
    let upload_ids_col = hot.upload_ids_col();
    let player_ids = hot.player_ids();
    let preflop_flags = hot.preflop_flags();
    let packed = hot.packed();
    let fin = hot.fin();

    let has_pos_filter = compiled_filter.pos_mask != 0;
    let exclude_walks = compiled_filter.exclude_walks;
    let only_with_hole_cards = compiled_filter.only_with_hole_cards;
    let has_hand_stack_filters = !compiled_filter.hand_stack_filters.is_empty();
    let need_stage_x = stage_base.is_some();

    let has_any_spec_filter = spec.vpip_only
        || spec.went_to_sd != TriFilter::Any
        || spec.saw_flop != TriFilter::Any
        || spec.allin_preflop != TriFilter::Any
        || spec.busted_only
        || spec.flop_players != FlopPlayersFilter::Any
        || !spec.pot_types.is_empty()
        || required_stas_mask != 0
        || spec.min_stack_bb.is_some()
        || spec.max_stack_bb.is_some()
        || spec.min_pot_bb.is_some()
        || spec.max_pot_bb.is_some()
        || spec.min_invested_bb.is_some()
        || spec.max_invested_bb.is_some()
        || spec.min_won_bb.is_some()
        || spec.min_lost_bb.is_some()
        || spec.min_abs_net_bb.is_some()
        || spec.min_stage_x.is_some()
        || spec.max_stage_x.is_some();

    let pot_types_has_bvb = spec.pot_types.contains(&PotTypeFilter::Bvb);
    let sec_pos = spec.sections.by_position;
    let sec_stack = spec.sections.by_stack;
    let sec_pot = spec.sections.by_pot_size;
    let sec_pot_type = spec.sections.by_pot_type;
    let sec_stas = spec.sections.by_stas_filters;
    let sec_br = spec.sections.by_br_stage;
    let sec_top = spec.sections.top_hands && top_cap > 0;
    let min_board_for_hs: u8 = match strength_street_opt {
        Some(HandStrengthStreet::Flop | HandStrengthStreet::Last) => 3,
        Some(HandStrengthStreet::Turn) => 4,
        Some(HandStrengthStreet::River) => 5,
        None => u8::MAX,
    };
    let spec_no_hs_opt: Option<PotReportSpec> = strength_street_opt.map(|_| {
        let mut s = spec.clone();
        s.sections.by_hand_strength = false;
        s
    });
    let need_stas = sec_stas || required_stas_mask != 0;
    let need_stack_bb = sec_stack || spec.min_stack_bb.is_some() || spec.max_stack_bb.is_some();
    let stack_is_effective = spec.stack_basis == PotReportStackBasis::Effective;
    let summary_from_by_pos = st.summary_from_by_pos;
    let n_stack_buckets = st.n_stack_buckets;
    let n_pot_buckets = st.n_pot_buckets;
    let mut ev_cursor: Option<EventSuperchunkCursor<'_>> = None;

    for h_idx in h_start..h_end {
        if ((h_idx - h_start) & 255) == 0 && pot_poll_cancel(cancel_flag, cancel) {
            return Err(crate::error::StatsError::Cancelled);
        }
        let hand = &hands[h_idx];
        if has_tombstones && tombstoned.contains(&hand.upload_id) {
            continue;
        }
        if !compiled_filter.matches_hand_header(hand) {
            continue;
        }
        let is_tourney = GameFormat::from_u8(hand.format).is_tournament();
        if (spec.busted_only || need_stage_x) && !is_tourney {
            continue;
        }
        let seat_range = hot.hand_seat_range(h_idx);
        if seat_range.is_empty() {
            continue;
        }

        // Decode hand-level `pot_meta` ONCE per hand; fall back cleanly on rare fallback hands.
        let hm_opt = meta.hand(h_idx).filter(|hm| !hm.needs_fallback());
        let Some(hm) = hm_opt else {
            let cursor = ev_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
            for slot in seat_range {
                let pid = player_ids[slot];
                if let Some(m) = large_matcher {
                    if !m.matches(pid, hand.timestamp_utc) {
                        continue;
                    }
                }
                if req_pf_flags != 0 && (preflop_flags[slot] & req_pf_flags) != req_pf_flags {
                    continue;
                }
                if has_tombstones && upload_ids_col.is_some_and(|c| tombstoned.contains(&c[slot])) {
                    continue;
                }
                let rec = hot.reconstruct_player_hand_rec(h_idx as u32, slot, hand);
                if !compiled_filter.matches_hand(hand, &rec) {
                    continue;
                }
                if !passes_cheap_prefilter(hand, &rec, spec) {
                    continue;
                }
                let events = cursor.read_for_hand(
                    hand,
                    rec.hand_local_idx,
                    0,
                    0,
                    || pot_poll_cancel(cancel_flag, cancel),
                )?;
                let a = analyze_hand(hand, &rec, events, spec.stack_basis, allin_mode, None);
                st.scanned += 1;
                if passes_full_spec(&a, spec, required_stas_mask)
                    && passes_stage_x_filter(stage_base, seg, hand, &rec, &a, spec)
                {
                    let defer_hs = strength_street_opt.is_some()
                        && packed[slot].hole_len() >= 2
                        && hand.board_lens[0] >= min_board_for_hs;
                    let rec_spec = if defer_hs {
                        spec_no_hs_opt.as_ref().unwrap_or(spec)
                    } else {
                        spec
                    };
                    record_matched_hand(
                        st,
                        total_cached_hands,
                        seg_idx,
                        hand,
                        &rec,
                        &a,
                        rec_spec,
                        stack_edges,
                        pot_edges,
                        sample_cap,
                        top_cap,
                    );
                }
            }
            continue;
        };

        // Hand-level constants computed ONCE per hand instead of 6x!
        let bb_u = hand.bb_units.max(1);
        let bb = bb_u as f64;
        let pot_bb = hm.final_pot_units.max(0) as f64 / bb;
        let pot_bb_001 = pot_bb * 0.01;
        let pot_bucket_idx = if sec_pot {
            find_edge_bucket(pot_bb, pot_edges)
        } else {
            0
        };
        let is_cash = !is_tourney;
        let currency = hand.currency;
        let hand_uid = hand.hand_uid;
        let n_players = hand.n_players;
        let hand_dead_sb = (hand.flags & hand_flags::HAS_DEAD_SB) != 0;
        let hand_has_flop = hand.board_lens[0] >= 3;
        let hand_has_river = hand.board_lens[0] >= 5;
        let has_postflop_dec = hm.has_postflop_decision();

        let pot_type = if hm.pf_raises == 0 {
            if hm.pf_limps > 0 {
                PotTypeFilter::Limped
            } else {
                PotTypeFilter::Unopened
            }
        } else if hm.pf_raises == 1 {
            PotTypeFilter::Srp
        } else if hm.pf_raises == 2 {
            PotTypeFilter::ThreeBet
        } else {
            PotTypeFilter::FourBetPlus
        };

        let blinds_mask = (if hm.sb_seat < 16 { 1u16 << hm.sb_seat } else { 0 })
            | (if hm.bb_seat < 16 { 1u16 << hm.bb_seat } else { 0 });
        let bvb_hand_ok = blinds_mask.count_ones() == 2
            && (hm.pf_nonfold_seats_mask & !blinds_mask) == 0
            && (hm.pf_nonfold_seats_mask & blinds_mask) != 0;

        let nonfolded_pf_count = n_players.saturating_sub(hm.pf_folded_mask.count_ones() as u8);
        let base_pf_allin_nonfolded = (hm.pf_allin_mask & !hm.pf_folded_mask).count_ones() as u8;
        let base_players_on_flop = if hm.flop_players_from_ev >= 2 {
            hm.flop_players_from_ev
        } else {
            nonfolded_pf_count.max(2)
        };
        let hand_is_mw = base_players_on_flop >= 3;
        let hand_flop_pt_idx: usize = match pot_type {
            PotTypeFilter::Srp => if hand_is_mw { 1 } else { 0 },
            PotTypeFilter::ThreeBet => if hand_is_mw { 3 } else { 2 },
            PotTypeFilter::FourBetPlus => 4,
            PotTypeFilter::Limped | PotTypeFilter::Unopened => 6,
            PotTypeFilter::Bvb => 8,
        };

        let br_stage_u8 = if sec_br {
            hand.battle_royale_stage().map_or(0, |s| s as u8)
        } else {
            0
        };
        let bb_u128 = bb_u as i128;
        let bb_2 = 2 * bb_u128;
        let bb_13 = 13 * bb_u128;
        let bb_30 = 30 * bb_u128;

        // Hand-level pot_bb / pot_types filter outcome (checked ONCE per hand).
        let hand_pot_bb_ok = spec.min_pot_bb.is_none_or(|lo| pot_bb >= lo)
            && spec.max_pot_bb.is_none_or(|hi| pot_bb <= hi);
        let hand_pot_type_direct_match = !spec.pot_types.is_empty()
            && spec
                .pot_types
                .iter()
                .any(|&pt| pt != PotTypeFilter::Bvb && pt == pot_type);
        let hand_pot_types_impossible =
            !spec.pot_types.is_empty() && !hand_pot_type_direct_match && !(pot_types_has_bvb && bvb_hand_ok);

        let mut pot_may_be_top =
            sec_top && pot_bb > 0.01 && st.largest_pots.would_accept(pot_bb);
        let batch_hand_const = seat_range.len() <= 16;
        let mut batch_all = BucketHandBatch::new();
        let mut batch_flop = BucketHandBatch::new();
        let mut batch_preflop = BucketHandBatch::new();
        let mut batch_hs_unk = BucketHandBatch::new();

        for slot in seat_range {
            let pid = player_ids[slot];
            if let Some(m) = large_matcher {
                if !m.matches(pid, hand.timestamp_utc) {
                    continue;
                }
            }
            let flags = preflop_flags[slot];
            if req_pf_flags != 0 && (flags & req_pf_flags) != req_pf_flags {
                continue;
            }
            if has_tombstones && upload_ids_col.is_some_and(|c| tombstoned.contains(&c[slot])) {
                continue;
            }
            if exclude_walks && (flags & pf_flags::BB_WALK) != 0 {
                continue;
            }
            let pk = packed[slot];
            if only_with_hole_cards && pk.hole_len() == 0 {
                continue;
            }
            let hero_pos_u8 =
                canonical_hero_position_raw(n_players, hand_dead_sb, pk.position(), flags);
            if has_pos_filter && (compiled_filter.pos_mask & (1u16 << (hero_pos_u8 & 15))) == 0 {
                continue;
            }
            let f = fin[slot];
            if has_hand_stack_filters && hand.bb_units > 0 {
                let start_bb = f.starting_stack as f64 / hand.bb_units as f64;
                if !compiled_filter
                    .hand_stack_filters
                    .iter()
                    .all(|sf| sf.matches_bb(start_bb))
                {
                    continue;
                }
            }

            let seat_idx = pk.seat_idx();
            let Some(sv) = meta.seat_vals(&hm, seat_idx) else {
                // Rare seat_idx >= 16 or out-of-bounds vals: exact event fallback.
                let rec = hot.reconstruct_player_hand_rec(h_idx as u32, slot, hand);
                if !passes_cheap_prefilter(hand, &rec, spec) {
                    continue;
                }
                let cursor = ev_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
                let events = cursor.read_for_hand(
                    hand,
                    rec.hand_local_idx,
                    0,
                    0,
                    || pot_poll_cancel(cancel_flag, cancel),
                )?;
                let a = analyze_hand(hand, &rec, events, spec.stack_basis, allin_mode, None);
                st.scanned += 1;
                if passes_full_spec(&a, spec, required_stas_mask)
                    && passes_stage_x_filter(stage_base, seg, hand, &rec, &a, spec)
                {
                    let defer_hs = strength_street_opt.is_some()
                        && pk.hole_len() >= 2
                        && hand.board_lens[0] >= min_board_for_hs;
                    let rec_spec = if defer_hs {
                        spec_no_hs_opt.as_ref().unwrap_or(spec)
                    } else {
                        spec
                    };
                    record_matched_hand(
                        st,
                        total_cached_hands,
                        seg_idx,
                        hand,
                        &rec,
                        &a,
                        rec_spec,
                        stack_edges,
                        pot_edges,
                        sample_cap,
                        top_cap,
                    );
                }
                continue;
            };

            let net_bb = f.net_units as f64 / bb;

            // Cheap pre-filter checks (exact match to `passes_cheap_prefilter`, BEFORE `st.scanned += 1`).
            if has_any_spec_filter {
                if spec.vpip_only && (flags & pf_flags::VPIP) == 0 {
                    continue;
                }
                if !spec.went_to_sd.matches((flags & pf_flags::WENT_TO_SD) != 0) {
                    continue;
                }
                if spec.saw_flop == TriFilter::Exclude && (flags & pf_flags::SAW_FLOP) != 0 {
                    continue;
                }
                if (spec.saw_flop == TriFilter::Only || spec.flop_players != FlopPlayersFilter::Any)
                    && (flags & pf_flags::SAW_FLOP) == 0
                    && !hand_has_flop
                {
                    continue;
                }
                if spec.busted_only && (f.starting_stack + f.net_units) > 100 {
                    continue;
                }
                if spec.stas_tags.len() == 1 {
                    let abs_net_u = (f.net_units as i128).abs();
                    let no_flop = (flags & pf_flags::SAW_FLOP) == 0 && !hand_has_flop;
                    let ok = match spec.stas_tags[0] {
                        StasFilterTag::Bust => is_tourney && (f.starting_stack + f.net_units) <= 100,
                        StasFilterTag::NetGt30 => abs_net_u > bb_30,
                        StasFilterTag::Net2To13 => !no_flop && abs_net_u >= bb_2 && abs_net_u <= bb_13,
                        StasFilterTag::Net13To30 => {
                            !no_flop && abs_net_u >= bb_13 && abs_net_u <= bb_30
                        }
                        StasFilterTag::Way3Flop => !no_flop && n_players >= 3,
                        StasFilterTag::AllinPf => !no_flop,
                    };
                    if !ok {
                        continue;
                    }
                }
                if spec.net_scope == NetThresholdScope::WholeHand {
                    if let Some(min_w) = spec.min_won_bb {
                        if net_bb < min_w {
                            continue;
                        }
                    }
                    if let Some(min_l) = spec.min_lost_bb {
                        if net_bb > -min_l.abs() {
                            continue;
                        }
                    }
                    if let Some(min_abs) = spec.min_abs_net_bb {
                        if net_bb.abs() < min_abs.abs() {
                            continue;
                        }
                    }
                }
                if !stack_is_effective
                    && (spec.min_stack_bb.is_some() || spec.max_stack_bb.is_some())
                {
                    let own_bb = f.starting_stack as f64 / bb;
                    if let Some(lo) = spec.min_stack_bb {
                        if own_bb < lo {
                            continue;
                        }
                    }
                    if let Some(hi) = spec.max_stack_bb {
                        if own_bb > hi {
                            continue;
                        }
                    }
                }
            }

            st.scanned += 1;

            if has_any_spec_filter && (!hand_pot_bb_ok || hand_pot_types_impossible) {
                continue;
            }

            let hero_bit = 1u16 << seat_idx;
            let hero_folded_pf = (hm.pf_folded_mask & hero_bit) != 0;
            let saw_flop = (flags & pf_flags::SAW_FLOP) != 0 || (hand_has_flop && !hero_folded_pf);
            let allin_pf = if saw_flop {
                let already_ai = (hm.pf_allin_mask & hero_bit) != 0;
                let hero_strict_allin_pf = already_ai
                    || (!hero_folded_pf
                        && f.starting_stack > 0
                        && (f.starting_stack - sv.inv_preflop) <= 0);
                let extra_ai = u8::from(hero_strict_allin_pf && !already_ai && !hero_folded_pf);
                let pf_allin_nonfolded = base_pf_allin_nonfolded + extra_ai;
                let active_at_flop = nonfolded_pf_count.saturating_sub(pf_allin_nonfolded);
                let any_pf_strict_allin = pf_allin_nonfolded > 0 || hero_strict_allin_pf;
                (any_pf_strict_allin || (!has_postflop_dec && hand_has_river))
                    && (hero_strict_allin_pf || active_at_flop <= 1)
            } else {
                false
            };
            let went_to_sd = (flags & pf_flags::WENT_TO_SD) != 0;
            let vpip = (flags & pf_flags::VPIP) != 0;
            let pfr = (flags & pf_flags::PFR) != 0;
            let busted = is_tourney && (f.starting_stack + f.net_units) <= 100;
            let is_bvb = bvb_hand_ok
                && (hero_pos_u8 == Position::Sb as u8 || hero_pos_u8 == Position::Bb as u8);
            let players_on_flop = if saw_flop { base_players_on_flop } else { 0 };
            let invested_bb = if sv.inv_excl_ante > 0 {
                sv.inv_excl_ante as f64 / bb
            } else {
                0.0
            };
            let stack_bb = if need_stack_bb || sec_top {
                let stack_units = if stack_is_effective {
                    if sv.first_eff_stack > 0 {
                        sv.first_eff_stack
                    } else {
                        let max_other = if hm.top1_pf_seat == seat_idx {
                            hm.top2_pf_stack
                        } else {
                            hm.top1_pf_stack
                        };
                        if max_other > 0 {
                            f.starting_stack.min(max_other)
                        } else {
                            f.starting_stack
                        }
                    }
                } else {
                    f.starting_stack
                };
                if stack_units > 0 {
                    stack_units as f64 / bb
                } else {
                    0.0
                }
            } else {
                0.0
            };

            let stas_mask = if need_stas {
                let abs_net_u = (f.net_units as i128).abs();
                let mut m = 0u8;
                if !allin_pf {
                    if saw_flop {
                        if abs_net_u >= bb_2 && abs_net_u <= bb_13 {
                            m |= StasFilterTag::Net2To13.bit();
                        }
                        if abs_net_u >= bb_13 && abs_net_u <= bb_30 {
                            m |= StasFilterTag::Net13To30.bit();
                        }
                        if players_on_flop == 3 {
                            m |= StasFilterTag::Way3Flop.bit();
                        }
                    }
                    if abs_net_u > bb_30 {
                        m |= StasFilterTag::NetGt30.bit();
                    }
                } else {
                    m |= StasFilterTag::AllinPf.bit();
                }
                if busted {
                    m |= StasFilterTag::Bust.bit();
                }
                m
            } else {
                0
            };

            // Full spec & stage-X filter (only entered when filters exist; completely skipped for unfiltered E04!).
            if has_any_spec_filter {
                if !spec.saw_flop.matches(saw_flop)
                    || !spec.allin_preflop.matches(allin_pf)
                    || !spec.went_to_sd.matches(went_to_sd)
                    || (spec.vpip_only && !vpip)
                    || (spec.busted_only && !busted)
                {
                    continue;
                }
                match spec.flop_players {
                    FlopPlayersFilter::Any => {}
                    FlopPlayersFilter::Hu if !saw_flop || players_on_flop != 2 => continue,
                    FlopPlayersFilter::ThreeWay if !saw_flop || players_on_flop != 3 => continue,
                    FlopPlayersFilter::Multiway if !saw_flop || players_on_flop < 3 => continue,
                    _ => {}
                }
                if !spec.pot_types.is_empty()
                    && !(hand_pot_type_direct_match || (pot_types_has_bvb && is_bvb))
                {
                    continue;
                }
                if required_stas_mask != 0 && (stas_mask & required_stas_mask) == 0 {
                    continue;
                }
                if let Some(lo) = spec.min_stack_bb {
                    if stack_bb < lo {
                        continue;
                    }
                }
                if let Some(hi) = spec.max_stack_bb {
                    if stack_bb > hi {
                        continue;
                    }
                }
                if let Some(lo) = spec.min_invested_bb {
                    if invested_bb < lo {
                        continue;
                    }
                }
                if let Some(hi) = spec.max_invested_bb {
                    if invested_bb > hi {
                        continue;
                    }
                }
                let metric_net = match spec.net_scope {
                    NetThresholdScope::WholeHand => net_bb,
                    NetThresholdScope::Postflop => {
                        if (!saw_flop || allin_pf)
                            && (spec.min_won_bb.is_some()
                                || spec.min_lost_bb.is_some()
                                || spec.min_abs_net_bb.is_some())
                        {
                            continue;
                        }
                        if saw_flop && !allin_pf {
                            (f.net_units + sv.inv_preflop) as f64 / bb
                        } else {
                            0.0
                        }
                    }
                };
                if let Some(min_w) = spec.min_won_bb {
                    if metric_net < min_w {
                        continue;
                    }
                }
                if let Some(min_l) = spec.min_lost_bb {
                    if metric_net > -min_l.abs() {
                        continue;
                    }
                }
                if let Some(min_abs) = spec.min_abs_net_bb {
                    if metric_net.abs() < min_abs.abs() {
                        continue;
                    }
                }
                if let Some(base) = stage_base {
                    if !seg.has_tournament_hashes() {
                        continue;
                    }
                    let th = seg.tournament_hash(h_idx as u32);
                    let Some(s0) = base.get(pid, hand.room_id, th) else {
                        continue;
                    };
                    if s0 <= 0 {
                        continue;
                    }
                    let mut t_sum = hm.table_stack_sum as i128;
                    let mut t_cnt = hm.table_stack_cnt;
                    if f.starting_stack > 0 && (hm.seen_stack_mask & hero_bit) == 0 {
                        t_sum += f.starting_stack as i128;
                        t_cnt += 1;
                    }
                    let avg_table_stack_units = if t_cnt > 0 {
                        t_sum as f64 / t_cnt as f64
                    } else {
                        f.starting_stack.max(0) as f64
                    };
                    let stage_x = avg_table_stack_units / (s0 as f64);
                    if let Some(lo) = spec.min_stage_x {
                        if stage_x < lo {
                            continue;
                        }
                    }
                    if let Some(hi) = spec.max_stage_x {
                        if stage_x > hi {
                            continue;
                        }
                    }
                }
            }

            let ev_bb = f.ev_net_units as f64 / bb;
            let postflop_saw_flop = saw_flop && !allin_pf;
            let wwsf_won = postflop_saw_flop
                && ((flags & (pf_flags::WWSF_WON | pf_flags::WON_ANY_POT)) != 0);

            st.matched += 1;
            let delta = BucketSeatDelta {
                hand_uid,
                net_bb,
                net_bb_sq: net_bb * net_bb,
                ev_bb,
                sd_bb: if went_to_sd { net_bb } else { 0.0 },
                nsd_bb: if went_to_sd { 0.0 } else { net_bb },
                pot_bb,
                invested_bb,
                sample_score: net_bb.abs() + pot_bb_001,
                net_units: f.net_units as i128,
                won: u64::from(net_bb > 1e-9),
                lost: u64::from(net_bb < -1e-9),
                vpip: u64::from(vpip),
                pfr: u64::from(pfr),
                saw_flop_any: u64::from(saw_flop),
                saw_flop: u64::from(postflop_saw_flop),
                wtsd: u64::from(postflop_saw_flop && went_to_sd),
                wwsf_won: u64::from(wwsf_won),
                is_cash,
                currency,
            };

            let seat_may_have_strength = strength_street_opt.is_some_and(|hs_st| {
                pk.hole_len() >= 2
                    && hand.board_lens[0] >= min_board_for_hs
                    && match hs_st {
                        HandStrengthStreet::Flop | HandStrengthStreet::Last => saw_flop,
                        HandStrengthStreet::Turn => {
                            saw_flop && ((flags & pf_flags::SAW_TURN) != 0 || sv.folded_street > 1)
                        }
                        HandStrengthStreet::River => {
                            saw_flop
                                && ((flags & pf_flags::SAW_TURN) != 0 || sv.folded_street > 1)
                                && ((flags & pf_flags::SAW_RIVER) != 0 || sv.folded_street > 2)
                        }
                    }
            });

            if sec_pos {
                let p_idx = if (hero_pos_u8 as usize) < 12 {
                    hero_pos_u8 as usize
                } else {
                    0
                };
                st.by_pos[p_idx].add_delta(&delta, sample_cap);
            }
            if sec_stack {
                let s_idx = find_edge_bucket(stack_bb, stack_edges);
                if s_idx < n_stack_buckets {
                    st.by_stack[s_idx].add_delta(&delta, sample_cap);
                }
            }
            if batch_hand_const {
                if !summary_from_by_pos
                    || (sec_pot && pot_bucket_idx < n_pot_buckets)
                    || (sec_br && br_stage_u8 != 0)
                {
                    batch_all.push(&delta);
                }
                if sec_pot_type {
                    if !saw_flop {
                        batch_preflop.push(&delta);
                    } else if hand_flop_pt_idx < 8 || hand_is_mw {
                        batch_flop.push(&delta);
                    }
                    if is_bvb {
                        st.by_pot_type[5].add_delta(&delta, sample_cap);
                    }
                }
                if strength_street_opt.is_some() && !seat_may_have_strength {
                    batch_hs_unk.push(&delta);
                }
            } else {
                if !summary_from_by_pos {
                    st.summary.add_delta(&delta, sample_cap);
                }
                if sec_pot && pot_bucket_idx < n_pot_buckets {
                    st.by_pot[pot_bucket_idx].add_delta(&delta, sample_cap);
                }
                if sec_pot_type {
                    if !saw_flop {
                        st.by_pot_type[8].add_delta(&delta, sample_cap);
                    } else {
                        if hand_flop_pt_idx < 8 {
                            st.by_pot_type[hand_flop_pt_idx].add_delta(&delta, sample_cap);
                        }
                        if hand_is_mw {
                            st.by_pot_type[7].add_delta(&delta, sample_cap);
                        }
                    }
                    if is_bvb {
                        st.by_pot_type[5].add_delta(&delta, sample_cap);
                    }
                }
                if sec_br && br_stage_u8 != 0 {
                    match br_stage_u8 {
                        1 => st.by_br_stage[0].add_delta(&delta, sample_cap),
                        2 => st.by_br_stage[2].add_delta(&delta, sample_cap),
                        3 => {
                            st.by_br_stage[1].add_delta(&delta, sample_cap);
                            if (2..=9).contains(&n_players) {
                                let idx = 3 + (9 - n_players) as usize;
                                st.by_br_stage[idx].add_delta(&delta, sample_cap);
                            }
                        }
                        _ => {}
                    }
                }
                if strength_street_opt.is_some() && !seat_may_have_strength {
                    st.hand_strength_unknown.add_delta(&delta, sample_cap);
                }
            }
            if sec_stas && stas_mask != 0 {
                let mut m = stas_mask & 0x3F;
                while m != 0 {
                    let i = m.trailing_zeros() as usize;
                    st.by_stas[i].add_delta(&delta, sample_cap);
                    m &= m - 1;
                }
            }
            if sec_top {
                let won_hit = net_bb > 0.01 && st.top_won.would_accept(net_bb);
                let lost_hit = !won_hit && net_bb < -0.01 && st.top_lost.would_accept(-net_bb);
                let ev_diff = (net_bb - ev_bb).abs();
                let ev_hit = ev_diff >= 0.5 && st.biggest_ev_diff.would_accept(ev_diff);
                if won_hit || lost_hit || pot_may_be_top || ev_hit {
                    let postflop_net_bb = if postflop_saw_flop {
                        (f.net_units + sv.inv_preflop) as f64 / bb
                    } else {
                        0.0
                    };
                    let top_hand = make_top_hand_from_hot(
                        hand,
                        pid,
                        seat_idx,
                        hero_pos_u8,
                        pot_bb,
                        net_bb,
                        ev_bb,
                        postflop_net_bb,
                        invested_bb,
                        stack_bb,
                        pot_type,
                        is_bvb,
                        players_on_flop,
                        allin_pf,
                        went_to_sd,
                        busted,
                        f.net_units,
                        hm.final_pot_units,
                        is_tourney,
                    );
                    if won_hit {
                        st.top_won
                            .push(top_hand.clone(), top_cap, cmp_won, |h| h.net_bb);
                    } else if lost_hit {
                        st.top_lost
                            .push(top_hand.clone(), top_cap, cmp_lost, |h| -h.net_bb);
                    }
                    if pot_may_be_top {
                        st.largest_pots.push(
                            top_hand.clone(),
                            top_cap,
                            cmp_largest_pot,
                            |h| h.pot_bb,
                        );
                        pot_may_be_top = pot_bb > 0.01 && st.largest_pots.would_accept(pot_bb);
                    }
                    if ev_hit {
                        st.biggest_ev_diff.push(
                            top_hand,
                            top_cap,
                            cmp_ev_diff,
                            |h| (h.net_bb - h.ev_bb).abs(),
                        );
                    }
                }
            }
        }

        if batch_hand_const {
            if batch_all.hands > 0 {
                if !summary_from_by_pos {
                    st.summary.add_hand_batch(
                        &batch_all,
                        hand_uid,
                        pot_bb,
                        is_cash,
                        currency,
                        sample_cap,
                    );
                }
                if sec_pot && pot_bucket_idx < n_pot_buckets {
                    st.by_pot[pot_bucket_idx].add_hand_batch(
                        &batch_all,
                        hand_uid,
                        pot_bb,
                        is_cash,
                        currency,
                        sample_cap,
                    );
                }
                if sec_br && br_stage_u8 != 0 {
                    match br_stage_u8 {
                        1 => st.by_br_stage[0].add_hand_batch(
                            &batch_all,
                            hand_uid,
                            pot_bb,
                            is_cash,
                            currency,
                            sample_cap,
                        ),
                        2 => st.by_br_stage[2].add_hand_batch(
                            &batch_all,
                            hand_uid,
                            pot_bb,
                            is_cash,
                            currency,
                            sample_cap,
                        ),
                        3 => {
                            st.by_br_stage[1].add_hand_batch(
                                &batch_all,
                                hand_uid,
                                pot_bb,
                                is_cash,
                                currency,
                                sample_cap,
                            );
                            if (2..=9).contains(&n_players) {
                                let idx = 3 + (9 - n_players) as usize;
                                st.by_br_stage[idx].add_hand_batch(
                                    &batch_all,
                                    hand_uid,
                                    pot_bb,
                                    is_cash,
                                    currency,
                                    sample_cap,
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
            if batch_preflop.hands > 0 {
                st.by_pot_type[8].add_hand_batch(
                    &batch_preflop,
                    hand_uid,
                    pot_bb,
                    is_cash,
                    currency,
                    sample_cap,
                );
            }
            if batch_flop.hands > 0 {
                if hand_flop_pt_idx < 8 {
                    st.by_pot_type[hand_flop_pt_idx].add_hand_batch(
                        &batch_flop,
                        hand_uid,
                        pot_bb,
                        is_cash,
                        currency,
                        sample_cap,
                    );
                }
                if hand_is_mw {
                    st.by_pot_type[7].add_hand_batch(
                        &batch_flop,
                        hand_uid,
                        pot_bb,
                        is_cash,
                        currency,
                        sample_cap,
                    );
                }
            }
            if batch_hs_unk.hands > 0 {
                st.hand_strength_unknown.add_hand_batch(
                    &batch_hs_unk,
                    hand_uid,
                    pot_bb,
                    is_cash,
                    currency,
                    sample_cap,
                );
            }
        }
    }
    Ok(())
}

/// Companion filtered `by_hand_strength` hole-card pass for Pool hot segments:
/// streams `player_hands.zst` rejecting ~82% of seats with `hole_len < 2` in 1 cycle (zero
/// `hands`/`pot_meta` DRAM misses!) and ~95% overall before evaluating `strength_slot` ONLY for
/// seats that reached the target street, updating ONLY `by_hand_strength` / `hand_strength_unknown`.
#[allow(clippy::too_many_arguments)]
fn eval_hot_pot_meta_strength_scan(
    seg: &SegmentReader,
    hands: &[HandRec],
    meta: &pot_meta_sidecar::PotMetaSegment,
    hs_street: HandStrengthStreet,
    spec: &PotReportSpec,
    compiled_filter: &crate::query::CompiledFilter,
    large_matcher: Option<&ExplicitMemberMatcher>,
    stage_base: Option<&StageBaseStacks>,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
    req_pf_flags: u64,
    required_stas_mask: u8,
    allin_mode: AllInMode,
    sample_cap: usize,
    cancel_flag: &AtomicBool,
    cancel: Option<&(dyn Fn() -> bool + Sync)>,
    blk_buf: &mut Vec<PlayerHandRec>,
    ph_raw_buf: &mut Vec<u8>,
    st: &mut ReportState,
) -> Result<()> {
    let min_board: u8 = match hs_street {
        HandStrengthStreet::Flop | HandStrengthStreet::Last => 3,
        HandStrengthStreet::Turn => 4,
        HandStrengthStreet::River => 5,
    };
    let mut ev_cursor: Option<EventSuperchunkCursor<'_>> = None;
    let mut stream_err: Option<crate::error::StatsError> = None;

    seg.for_each_player_block_bulk_cancellable(
        Some(cancel_flag),
        blk_buf,
        ph_raw_buf,
        |blk| {
            if stream_err.is_some() {
                return;
            }
            if pot_poll_cancel(cancel_flag, cancel) {
                stream_err = Some(crate::error::StatsError::Cancelled);
                return;
            }
            for (idx_b, &raw_rec) in blk.iter().enumerate() {
                if (idx_b & 255) == 0 && pot_poll_cancel(cancel_flag, cancel) {
                    stream_err = Some(crate::error::StatsError::Cancelled);
                    return;
                }
                // Fast reject ~82% of Pool seats before any `hands` / `pot_meta` DRAM read!
                if raw_rec.hole_len < 2 {
                    continue;
                }
                if req_pf_flags != 0 && (raw_rec.preflop_flags & req_pf_flags) != req_pf_flags {
                    continue;
                }
                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                    continue;
                }
                if let Some(m) = large_matcher {
                    if !m.contains_player(raw_rec.player_id) {
                        continue;
                    }
                }
                let h_idx = raw_rec.hand_local_idx as usize;
                let Some(hand) = hands.get(h_idx) else {
                    continue;
                };
                if hand.board_lens[0] < min_board {
                    continue;
                }
                if has_tombstones && tombstoned.contains(&hand.upload_id) {
                    continue;
                }
                if let Some(m) = large_matcher {
                    if !m.matches(raw_rec.player_id, hand.timestamp_utc) {
                        continue;
                    }
                }
                if !compiled_filter.matches_hand_non_card(hand, &raw_rec) {
                    continue;
                }
                if !passes_cheap_prefilter(hand, &raw_rec, spec) {
                    continue;
                }

                let hm_opt = meta.hand(h_idx).filter(|hm| !hm.needs_fallback());
                let a = if let Some(hm) = hm_opt {
                    let seat_idx = raw_rec.seat_idx;
                    if let Some(sv) = meta.seat_vals(&hm, seat_idx) {
                        // Exact partition with `eval_hot_pot_meta_hand_range`:
                        // seats that did not see the target street were already counted into
                        // `st.hand_strength_unknown` by Pass A!
                        let hero_bit = 1u16 << seat_idx;
                        let hero_folded_pf = (hm.pf_folded_mask & hero_bit) != 0;
                        let saw_flop = (raw_rec.preflop_flags & pf_flags::SAW_FLOP) != 0
                            || (hand.board_lens[0] >= 3 && !hero_folded_pf);
                        let saw_target = match hs_street {
                            HandStrengthStreet::Flop | HandStrengthStreet::Last => saw_flop,
                            HandStrengthStreet::Turn => {
                                saw_flop
                                    && ((raw_rec.preflop_flags & pf_flags::SAW_TURN) != 0
                                        || sv.folded_street > 1)
                            }
                            HandStrengthStreet::River => {
                                saw_flop
                                    && ((raw_rec.preflop_flags & pf_flags::SAW_TURN) != 0
                                        || sv.folded_street > 1)
                                    && ((raw_rec.preflop_flags & pf_flags::SAW_RIVER) != 0
                                        || sv.folded_street > 2)
                            }
                        };
                        if !saw_target {
                            continue;
                        }
                        let Some(a_fast) = analyze_seat_from_pot_meta(
                            hand,
                            &raw_rec,
                            meta,
                            h_idx,
                            spec.stack_basis,
                            Some(hs_street),
                        ) else {
                            continue;
                        };
                        a_fast
                    } else {
                        let cursor =
                            ev_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
                        let events = match cursor.read_for_hand(
                            hand,
                            raw_rec.hand_local_idx,
                            0,
                            0,
                            || pot_poll_cancel(cancel_flag, cancel),
                        ) {
                            Ok(ev) => ev,
                            Err(e) => {
                                stream_err = Some(e);
                                return;
                            }
                        };
                        analyze_hand(
                            hand,
                            &raw_rec,
                            events,
                            spec.stack_basis,
                            allin_mode,
                            Some(hs_street),
                        )
                    }
                } else {
                    let cursor = ev_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
                    let events = match cursor.read_for_hand(
                        hand,
                        raw_rec.hand_local_idx,
                        0,
                        0,
                        || pot_poll_cancel(cancel_flag, cancel),
                    ) {
                        Ok(ev) => ev,
                        Err(e) => {
                            stream_err = Some(e);
                            return;
                        }
                    };
                    analyze_hand(
                        hand,
                        &raw_rec,
                        events,
                        spec.stack_basis,
                        allin_mode,
                        Some(hs_street),
                    )
                };

                if passes_full_spec(&a, spec, required_stas_mask)
                    && passes_stage_x_filter(stage_base, seg, hand, &raw_rec, &a, spec)
                {
                    st.has_strength_updates = true;
                    let delta = BucketSeatDelta::from_analyzed(&a);
                    if let Some(slot) = a
                        .strength_slot
                        .filter(|&s| (s as usize) < st.by_hand_strength.len())
                    {
                        st.by_hand_strength[slot as usize].add_delta(&delta, sample_cap);
                    } else {
                        st.hand_strength_unknown.add_delta(&delta, sample_cap);
                    }
                }
            }
        },
    )?;
    if let Some(e) = stream_err {
        return Err(e);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn compute_pot_report_inner(
    db: &Database,
    subject: &Subject,
    subject_label: &str,
    spec: &PotReportSpec,
    collect_index: bool,
    precomputed_mtt_entries: Option<Option<MttEntriesSummary>>,
    cancel: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<(PotReportResult, Option<CachedPotHandIndex>)> {
    let t0 = Instant::now();
    let stack_edges = sanitize_edges(&spec.stack_edges_bb, &default_stack_edges_bb());
    let pot_edges = sanitize_edges(&spec.pot_edges_bb, &default_pot_edges_bb());
    let n_stack_buckets = stack_edges.len() + 1;
    let n_pot_buckets = pot_edges.len() + 1;
    let sample_cap = spec.max_bucket_sample_hands.min(100);
    let top_cap = spec.top_hands_limit.min(200);

    let mut required_stas_mask = 0u8;
    for &t in &spec.stas_tags {
        required_stas_mask |= t.bit();
    }

    let compiled_filter = spec.filter.compile(subject);
    let need_dec_stacks = !compiled_filter.decision_stack_filters.is_empty();
    let spot_rt = SpotStatRuntime::compile(
        spec.spot_stat_spec.as_ref(),
        spec.spot_stat_match.as_deref(),
        spec.filter.allin_mode,
    )?;
    let strength_street_opt = spec
        .sections
        .by_hand_strength
        .then_some(spec.hand_strength_street);
    if cancel.is_some_and(|c| c()) {
        return Err(crate::error::StatsError::Cancelled);
    }
    if compiled_filter.impossible {
        let mtt = precomputed_mtt_entries.unwrap_or(None);
        let empty_idx = if collect_index {
            Some(CachedPotHandIndex { hands: Vec::new() })
        } else {
            None
        };
        return Ok((
            finalize_report(
                subject_label,
                t0.elapsed().as_secs_f64() * 1000.0,
                ReportState::new_boxed(n_stack_buckets, n_pot_buckets, false),
                stack_edges,
                pot_edges,
                sample_cap,
                top_cap,
                &spec.sections,
                spec.hand_strength_street,
                mtt,
            ),
            empty_idx,
        ));
    }

    let tombstoned = load_tombstoned_set(db)?;
    let has_tombstones = !tombstoned.is_empty();
    let has_overlays = db_has_live_overlays(db);
    let cancel_flag = AtomicBool::new(false);
    let total_cached_hands = AtomicUsize::new(0);
    // Never filter by `HAS_HOLE_CARDS` before `apply_card_overlay` when live overlays exist!
    let req_pf_flags: u64 = if spec.vpip_only { pf_flags::VPIP } else { 0 }
        | if spec.went_to_sd == TriFilter::Only {
            pf_flags::WENT_TO_SD
        } else {
            0
        }
        | if spec.filter.only_with_hole_cards && !has_overlays {
            pf_flags::HAS_HOLE_CARDS
        } else {
            0
        };

    let mtt_format_mask = if spec.filter.game_formats.is_empty() {
        MTT_ALLOWED_FORMAT_MASK
    } else {
        MTT_SELECTABLE_FORMAT_MASK & compiled_filter.format_mask
    };
    let collect_mtt_inline = precomputed_mtt_entries.is_none()
        && mtt_format_mask != 0
        && req_pf_flags == 0
        && subject.explicit_members().is_some_and(|ms| {
            !ms.is_empty()
                && ms.len() <= MTT_STUBS_MEMBER_THRESHOLD
                && ms
                    .iter()
                    .all(|m| m.min_timestamp_utc.is_none() && m.max_timestamp_utc.is_none())
        })
        && compiled_filter.pos_mask == 0
        && !compiled_filter.exclude_walks
        && !compiled_filter.only_with_hole_cards
        && compiled_filter.min_bb_units.is_none()
        && compiled_filter.max_bb_units.is_none()
        && compiled_filter.min_tournament_level.is_none()
        && compiled_filter.max_tournament_level.is_none()
        && spec.min_stage_x.is_none()
        && spec.max_stage_x.is_none()
        && compiled_filter.min_timestamp_utc.is_none()
        && compiled_filter.max_timestamp_utc.is_none()
        && compiled_filter.min_table_max.is_none()
        && compiled_filter.max_table_max.is_none()
        && compiled_filter.min_players.is_none()
        && compiled_filter.max_players.is_none()
        && compiled_filter.board_texture_all == 0
        && compiled_filter.board_texture_any == 0
        && compiled_filter.board_texture_none == 0
        && compiled_filter.hand_flags_all == 0
        && compiled_filter.hand_flags_none == 0
        && compiled_filter.br_stage_mask == 0
        && !compiled_filter.has_any_stack_filter
        && !need_dec_stacks
        && !spec.vpip_only
        && spec.went_to_sd == TriFilter::Any
        && spec.saw_flop == TriFilter::Any
        && spec.flop_players == FlopPlayersFilter::Any
        && spec.allin_preflop == TriFilter::Any
        && !spec.busted_only
        && spec.pot_types.is_empty()
        && spec.stas_tags.is_empty()
        && spec.spot_stat_spec.is_none()
        && spec.min_won_bb.is_none()
        && spec.min_lost_bb.is_none()
        && spec.min_abs_net_bb.is_none()
        && spec.min_invested_bb.is_none()
        && spec.max_invested_bb.is_none()
        && spec.min_pot_bb.is_none()
        && spec.max_pot_bb.is_none()
        && !(spec.stack_basis == PotReportStackBasis::Own
            && (spec.min_stack_bb.is_some() || spec.max_stack_bb.is_some()));

    let stage_base = if spec.min_stage_x.is_some() || spec.max_stage_x.is_some() {
        Some(collect_stage_base_stacks(
            db,
            subject,
            &spec.filter,
            &tombstoned,
            cancel,
        )?)
    } else {
        None
    };

    let allin_mode = spec.filter.allin_mode;
    let overlays = db.card_overlay_view();
    let can_use_pot_meta = !need_dec_stacks && spot_rt.is_none();
    let allow_build_meta = !db.is_read_only();
    let used_hand_seats_hot = AtomicBool::new(false);

    let explicit_list = subject.explicit_members();
    let large_matcher = explicit_list
        .as_ref()
        .filter(|ms| ms.len() > LARGE_EXPLICIT_MEMBER_THRESHOLD)
        .map(|ms| ExplicitMemberMatcher::from_members(ms));

    let summary_from_by_pos = spec.sections.by_position;
    let mut final_state: Box<ReportState> = match explicit_list {
        Some(ref members) if members.is_empty() => ReportState::new_boxed_with_summary(
            n_stack_buckets,
            n_pot_buckets,
            collect_index,
            summary_from_by_pos,
        ),
        Some(members) if members.len() <= LARGE_EXPLICIT_MEMBER_THRESHOLD => {
            let mut seg_groups = Vec::new();
            for (seg_idx, seg) in db.segments().iter().enumerate() {
                let hdr = seg.header();
                if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                    continue;
                }
                if hdr.n_hands == 0 || !compiled_filter.segment_may_match(hdr) {
                    continue;
                }
                if stage_base.is_some()
                    && (!seg.has_tournament_hashes()
                        || (hdr.format_mask != 0 && (hdr.format_mask & ALL_TOURNEY_FORMAT_MASK) == 0))
                {
                    continue;
                }
                let mut seg_members: Vec<(u64, Option<i64>, Option<i64>)> = Vec::new();
                for m in &members {
                    if let Some(lo) = m.min_timestamp_utc {
                        if hdr.max_timestamp_utc < lo {
                            continue;
                        }
                    }
                    if let Some(hi) = m.max_timestamp_utc {
                        if hdr.min_timestamp_utc > hi {
                            continue;
                        }
                    }
                    if seg.player_csr_entry(m.player_id).is_some() {
                        seg_members.push((m.player_id, m.min_timestamp_utc, m.max_timestamp_utc));
                    }
                }
                if !seg_members.is_empty() {
                    seg_groups.push((seg_idx as u32, seg, seg_members));
                }
            }

            let eval_explicit_slice = |seg_idx: u32,
                                       seg: &SegmentReader,
                                       hands: &[HandRec],
                                       slice: &[PlayerHandRec],
                                       pot_meta: Option<&pot_meta_sidecar::PotMetaSegment>,
                                       st: &mut ReportState,
                                       spot_scratch: &mut Option<crate::vm::HandScratch>|
             -> Result<()> {
                let mut ev_cursor = EventSuperchunkCursor::new(seg);
                let last_b_idx = slice
                    .last()
                    .map_or(0, |r| seg.event_block_for_hand_idx(r.hand_local_idx));
                let mut idx_r = 0usize;
                let total_len = slice.len();
                while idx_r < total_len {
                    if (idx_r & 63) == 0 && pot_poll_cancel(&cancel_flag, cancel) {
                        return Err(crate::error::StatsError::Cancelled);
                    }
                    let h_local = slice[idx_r].hand_local_idx;
                    let mut group_end = idx_r + 1;
                    while group_end < total_len && slice[group_end].hand_local_idx == h_local {
                        group_end += 1;
                    }
                    let Some(hand) = hands.get(h_local as usize) else {
                        idx_r = group_end;
                        continue;
                    };

                    if let Some(meta) = pot_meta {
                        for raw_rec in &slice[idx_r..group_end] {
                            let mut rec = *raw_rec;
                            if has_overlays {
                                overlays.apply(&mut rec);
                                if compiled_filter.only_with_hole_cards && rec.hole_len == 0 {
                                    continue;
                                }
                            }
                            let a = if let Some(a_fast) = analyze_seat_from_pot_meta(
                                hand,
                                &rec,
                                meta,
                                h_local as usize,
                                spec.stack_basis,
                                strength_street_opt,
                            ) {
                                a_fast
                            } else {
                                let events = ev_cursor.read_for_hand(
                                    hand,
                                    h_local,
                                    total_len.saturating_sub(idx_r + 1),
                                    last_b_idx,
                                    || pot_poll_cancel(&cancel_flag, cancel),
                                )?;
                                analyze_hand(
                                    hand,
                                    &rec,
                                    events,
                                    spec.stack_basis,
                                    allin_mode,
                                    strength_street_opt,
                                )
                            };
                            st.scanned += 1;
                            if passes_full_spec(&a, spec, required_stas_mask)
                                && passes_stage_x_filter(
                                    stage_base.as_ref(),
                                    seg,
                                    hand,
                                    &rec,
                                    &a,
                                    spec,
                                )
                            {
                                record_matched_hand(
                                    st,
                                    &total_cached_hands,
                                    seg_idx,
                                    hand,
                                    &rec,
                                    &a,
                                    spec,
                                    &stack_edges,
                                    &pot_edges,
                                    sample_cap,
                                    top_cap,
                                );
                            }
                        }
                        idx_r = group_end;
                        continue;
                    }

                    let group_len = group_end - idx_r;
                    if group_len == 1 {
                        let mut rec = slice[idx_r];
                        if has_overlays {
                            overlays.apply(&mut rec);
                            if compiled_filter.only_with_hole_cards && rec.hole_len == 0 {
                                idx_r = group_end;
                                continue;
                            }
                        }
                        let events = ev_cursor.read_for_hand(
                            hand,
                            h_local,
                            total_len.saturating_sub(idx_r + 1),
                            last_b_idx,
                            || pot_poll_cancel(&cancel_flag, cancel),
                        )?;
                        if need_dec_stacks
                            && !crate::vm::hand_matches_decision_stacks(
                                hand,
                                &rec,
                                events,
                                &compiled_filter,
                            )
                        {
                            idx_r = group_end;
                            continue;
                        }
                        st.scanned += 1;
                        let a = analyze_hand(
                            hand,
                            &rec,
                            events,
                            spec.stack_basis,
                            allin_mode,
                            strength_street_opt,
                        );
                        if passes_full_spec(&a, spec, required_stas_mask)
                            && passes_stage_x_filter(
                                stage_base.as_ref(),
                                seg,
                                hand,
                                &rec,
                                &a,
                                spec,
                            )
                            && passes_spot_stat(
                                spot_rt.as_ref(),
                                spot_scratch,
                                hand,
                                &rec,
                                events,
                            )
                        {
                            record_matched_hand(
                                st,
                                &total_cached_hands,
                                seg_idx,
                                hand,
                                &rec,
                                &a,
                                spec,
                                &stack_edges,
                                &pot_edges,
                                sample_cap,
                                top_cap,
                            );
                        }
                    } else {
                        let events = ev_cursor.read_for_hand(
                            hand,
                            h_local,
                            total_len.saturating_sub(idx_r + 1),
                            last_b_idx,
                            || pot_poll_cancel(&cancel_flag, cancel),
                        )?;
                        let shared = analyze_hand_shared(hand, events);
                        for raw_rec in &slice[idx_r..group_end] {
                            let mut rec = *raw_rec;
                            if has_overlays {
                                overlays.apply(&mut rec);
                                if compiled_filter.only_with_hole_cards && rec.hole_len == 0 {
                                    continue;
                                }
                            }
                            if need_dec_stacks
                                && !crate::vm::hand_matches_decision_stacks(
                                    hand,
                                    &rec,
                                    events,
                                    &compiled_filter,
                                )
                            {
                                continue;
                            }
                            st.scanned += 1;
                            let a = analyze_seat_from_shared(
                                hand,
                                &rec,
                                &shared,
                                events,
                                spec.stack_basis,
                                allin_mode,
                                strength_street_opt,
                            );
                            if passes_full_spec(&a, spec, required_stas_mask)
                                && passes_stage_x_filter(
                                    stage_base.as_ref(),
                                    seg,
                                    hand,
                                    &rec,
                                    &a,
                                    spec,
                                )
                                && passes_spot_stat(
                                    spot_rt.as_ref(),
                                    spot_scratch,
                                    hand,
                                    &rec,
                                    events,
                                )
                            {
                                record_matched_hand(
                                    st,
                                    &total_cached_hands,
                                    seg_idx,
                                    hand,
                                    &rec,
                                    &a,
                                    spec,
                                    &stack_edges,
                                    &pot_edges,
                                    sample_cap,
                                    top_cap,
                                );
                            }
                        }
                    }
                    idx_r = group_end;
                }
                Ok(())
            };

            let mut total = ReportState::new_boxed_with_summary(
                n_stack_buckets,
                n_pot_buckets,
                collect_index,
                summary_from_by_pos,
            );
            if seg_groups.len() <= 8 {
                for (seg_idx, seg, seg_members) in seg_groups {
                    if pot_poll_cancel(&cancel_flag, cancel) {
                        return Err(crate::error::StatsError::Cancelled);
                    }
                    let hands = seg.hands();
                    let mut recs = seg.read_multi_player_hands_ephemeral_cancellable(
                        &seg_members,
                        req_pf_flags,
                        true,
                        Some(&cancel_flag),
                        |raw_rec, min_ts, max_ts| {
                            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                return false;
                            }
                            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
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
                            if has_overlays {
                                if !compiled_filter.matches_hand_non_card(hand, raw_rec) {
                                    return false;
                                }
                            } else if !compiled_filter.matches_hand(hand, raw_rec) {
                                return false;
                            }
                            passes_cheap_prefilter(hand, raw_rec, spec)
                        },
                    )?;
                    if recs.is_empty() {
                        continue;
                    }
                    if seg_members.len() > 1 {
                        if recs.len() >= 16_384 {
                            stats_pool().install(|| {
                                recs.par_sort_unstable_by_key(|r| {
                                    (r.hand_local_idx, r.player_id, r.seat_idx)
                                });
                            });
                        } else {
                            recs.sort_unstable_by_key(|r| {
                                (r.hand_local_idx, r.player_id, r.seat_idx)
                            });
                        }
                        recs.dedup_by_key(|r| (r.hand_local_idx, r.player_id, r.seat_idx));
                    }
                    if collect_mtt_inline && (seg.header().format_mask & mtt_format_mask) != 0 {
                        let th_slice = seg.tournament_hashes_slice();
                        for rec in &recs {
                            if let Some(hand) = hands.get(rec.hand_local_idx as usize) {
                                if (mtt_format_mask & (1u32 << (hand.format & 31))) != 0 {
                                    let th = th_slice
                                        .and_then(|s| s.get(rec.hand_local_idx as usize).copied())
                                        .unwrap_or(0);
                                    total.mtt_stubs.push(MttHandStub {
                                        player_id: rec.player_id,
                                        room_id: hand.room_id,
                                        game_format: hand.format,
                                        buyin_cents: hand.buyin_cents,
                                        buyin_usd_cents: hand.buyin_usd_cents(),
                                        buyin_currency: hand.buyin_currency,
                                        buyin_known: hand.buyin_is_known(),
                                        tournament_hash: th,
                                        timestamp_utc: hand.timestamp_utc,
                                        hand_uid: hand.hand_uid,
                                        starting_stack: rec.starting_stack,
                                        final_stack: rec.starting_stack.saturating_add(rec.net_units),
                                        bb_units: hand.bb_units,
                                        net_units: rec.net_units,
                                        ev_net_units: rec.ev_net_units,
                                        went_to_sd: (rec.preflop_flags & pf_flags::WENT_TO_SD) != 0,
                                        in_exact_window: true,
                                    });
                                }
                            }
                        }
                    }
                    let pot_meta = if can_use_pot_meta {
                        let should_build = allow_build_meta
                            && recs.len().saturating_mul(4) >= hands.len();
                        pot_meta_sidecar::load_or_build_pot_meta(
                            seg,
                            should_build,
                            Some(&cancel_flag),
                        )
                    } else {
                        None
                    };
                    if pot_poll_cancel(&cancel_flag, cancel) {
                        return Err(crate::error::StatsError::Cancelled);
                    }
                    if recs.len() >= 512 {
                        let target = (recs.len() / 64).clamp(128, 2_048);
                        let mut ranges = Vec::new();
                        let mut s = 0usize;
                        while s < recs.len() {
                            let mut e = (s + target).min(recs.len());
                            if e < recs.len() {
                                let b = seg.event_block_for_hand_idx(recs[e - 1].hand_local_idx);
                                while e < recs.len()
                                    && seg.event_block_for_hand_idx(recs[e].hand_local_idx) == b
                                {
                                    e += 1;
                                }
                            }
                            ranges.push((s, e));
                            s = e;
                        }
                        let seg_st = stats_pool().install(|| {
                            ranges
                                .into_par_iter()
                                .try_fold(
                                    || {
                                        (
                                            ReportState::new_boxed_with_summary(
                                                n_stack_buckets,
                                                n_pot_buckets,
                                                collect_index,
                                                summary_from_by_pos,
                                            ),
                                            None::<crate::vm::HandScratch>,
                                        )
                                    },
                                    |(mut st, mut spot_scratch), (rs, re)| -> Result<_> {
                                        eval_explicit_slice(
                                            seg_idx,
                                            seg,
                                            hands,
                                            &recs[rs..re],
                                            pot_meta.as_ref(),
                                            &mut st,
                                            &mut spot_scratch,
                                        )?;
                                        Ok((st, spot_scratch))
                                    },
                                )
                                .map(|res| res.map(|(st, _)| st))
                                .try_reduce(
                                    || {
                                        ReportState::new_boxed_with_summary(
                                            n_stack_buckets,
                                            n_pot_buckets,
                                            collect_index,
                                            summary_from_by_pos,
                                        )
                                    },
                                    |mut a, b| {
                                        a.merge(b, sample_cap, top_cap);
                                        Ok(a)
                                    },
                                )
                        })?;
                        total.merge(seg_st, sample_cap, top_cap);
                    } else {
                        let mut spot_scratch: Option<crate::vm::HandScratch> = None;
                        eval_explicit_slice(
                            seg_idx,
                            seg,
                            hands,
                            &recs,
                            pot_meta.as_ref(),
                            &mut total,
                            &mut spot_scratch,
                        )?;
                    }
                }
            } else {
                total = stats_pool().install(|| {
                    seg_groups
                        .into_par_iter()
                        .try_fold(
                            || {
                                (
                                    ReportState::new_boxed_with_summary(
                                        n_stack_buckets,
                                        n_pot_buckets,
                                        collect_index,
                                        summary_from_by_pos,
                                    ),
                                    None::<crate::vm::HandScratch>,
                                )
                            },
                            |(mut st, mut spot_scratch), (seg_idx, seg, seg_members)| -> Result<_> {
                                if pot_poll_cancel(&cancel_flag, cancel) {
                                    return Err(crate::error::StatsError::Cancelled);
                                }
                                let hands = seg.hands();
                                let mut recs = seg.read_multi_player_hands_ephemeral_cancellable(
                                    &seg_members,
                                    req_pf_flags,
                                    false,
                                    Some(&cancel_flag),
                                    |raw_rec, min_ts, max_ts| {
                                        if has_tombstones && tombstoned.contains(&raw_rec.upload_id)
                                        {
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
                                        if has_overlays {
                                            if !compiled_filter.matches_hand_non_card(hand, raw_rec) {
                                                return false;
                                            }
                                        } else if !compiled_filter.matches_hand(hand, raw_rec) {
                                            return false;
                                        }
                                        passes_cheap_prefilter(hand, raw_rec, spec)
                                    },
                                )?;
                                if recs.is_empty() {
                                    return Ok((st, spot_scratch));
                                }
                                if seg_members.len() > 1 {
                                    recs.sort_unstable_by_key(|r| {
                                        (r.hand_local_idx, r.player_id, r.seat_idx)
                                    });
                                    recs.dedup_by_key(|r| {
                                        (r.hand_local_idx, r.player_id, r.seat_idx)
                                    });
                                }
                                if collect_mtt_inline
                                    && (seg.header().format_mask & mtt_format_mask) != 0
                                {
                                    let th_slice = seg.tournament_hashes_slice();
                                    for rec in &recs {
                                        if let Some(hand) = hands.get(rec.hand_local_idx as usize) {
                                            if (mtt_format_mask & (1u32 << (hand.format & 31))) != 0 {
                                                let th = th_slice
                                                    .and_then(|s| {
                                                        s.get(rec.hand_local_idx as usize).copied()
                                                    })
                                                    .unwrap_or(0);
                                                st.mtt_stubs.push(MttHandStub {
                                                    player_id: rec.player_id,
                                                    room_id: hand.room_id,
                                                    game_format: hand.format,
                                                    buyin_cents: hand.buyin_cents,
                                                    buyin_usd_cents: hand.buyin_usd_cents(),
                                                    buyin_currency: hand.buyin_currency,
                                                    buyin_known: hand.buyin_is_known(),
                                                    tournament_hash: th,
                                                    timestamp_utc: hand.timestamp_utc,
                                                    hand_uid: hand.hand_uid,
                                                    starting_stack: rec.starting_stack,
                                                    final_stack: rec
                                                        .starting_stack
                                                        .saturating_add(rec.net_units),
                                                    bb_units: hand.bb_units,
                                                    net_units: rec.net_units,
                                                    ev_net_units: rec.ev_net_units,
                                                    went_to_sd: (rec.preflop_flags
                                                        & pf_flags::WENT_TO_SD)
                                                        != 0,
                                                    in_exact_window: true,
                                                });
                                            }
                                        }
                                    }
                                }
                                let pot_meta = if can_use_pot_meta {
                                    let should_build = allow_build_meta
                                        && recs.len().saturating_mul(4) >= hands.len();
                                    pot_meta_sidecar::load_or_build_pot_meta(
                                        seg,
                                        should_build,
                                        Some(&cancel_flag),
                                    )
                                } else {
                                    None
                                };
                                if pot_poll_cancel(&cancel_flag, cancel) {
                                    return Err(crate::error::StatsError::Cancelled);
                                }
                                eval_explicit_slice(
                                    seg_idx,
                                    seg,
                                    hands,
                                    &recs,
                                    pot_meta.as_ref(),
                                    &mut st,
                                    &mut spot_scratch,
                                )?;
                                Ok((st, spot_scratch))
                            },
                        )
                        .map(|res| res.map(|(st, _)| st))
                        .try_reduce(
                            || {
                                ReportState::new_boxed_with_summary(
                                    n_stack_buckets,
                                    n_pot_buckets,
                                    collect_index,
                                    summary_from_by_pos,
                                )
                            },
                            |mut a, b| {
                                a.merge(b, sample_cap, top_cap);
                                Ok(a)
                            },
                        )
                })?;
            }
            total
        }
        _ => {
            // RoomFilter / AllPlayers / large Cohort/Alias (> 2_048 members):
            // 1. Zero-event `pot_meta.bin` sidecar + 64-block bulk player streaming (when available).
            // 2. Superchunk event-block-ordered single-pass `analyze_hand_shared` via `hand_players_index()`.
            // 3. Fallback: 64-block bulk player streaming + `EventSuperchunkCursor`.
            let matching_segs: Vec<(u32, _)> = db
                .segments()
                .iter()
                .enumerate()
                .filter(|(_, seg)| {
                    let hdr = seg.header();
                    if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                        return false;
                    }
                    hdr.n_hands > 0
                        && compiled_filter.segment_may_match(hdr)
                        && (stage_base.is_none()
                            || (seg.has_tournament_hashes()
                                && (hdr.format_mask == 0
                                    || (hdr.format_mask & ALL_TOURNEY_FORMAT_MASK) != 0)))
                })
                .map(|(i, s)| (i as u32, s))
                .collect();

            // Pre-disable `CachedPotHand` collection when an unfiltered Pool/Room scan is
            // mathematically guaranteed to exceed `MAX_CACHED_POT_HANDS`: avoids decompressing
            // `player_hands.zst` and allocating ~112 MiB for the first 1M seats only to discard
            // them on overflow, letting 100% of segments hit zero-Zstd `hand_seats_hot` from hand #0.
            let pool_unfiltered = matches!(subject, Subject::AllPlayers | Subject::RoomFilter(_))
                && req_pf_flags == 0
                && compiled_filter.game_mask == 0
                && compiled_filter.format_mask == 0
                && compiled_filter.pos_mask == 0
                && !compiled_filter.exclude_walks
                && !compiled_filter.only_with_hole_cards
                && compiled_filter.min_bb_units.is_none()
                && compiled_filter.max_bb_units.is_none()
                && !compiled_filter.has_buyin_filter
                && !compiled_filter.has_level_filter
                && compiled_filter.min_timestamp_utc.is_none()
                && compiled_filter.max_timestamp_utc.is_none()
                && compiled_filter.min_table_max.is_none()
                && compiled_filter.max_table_max.is_none()
                && compiled_filter.min_players.is_none()
                && compiled_filter.max_players.is_none()
                && compiled_filter.board_texture_all == 0
                && compiled_filter.board_texture_any == 0
                && compiled_filter.board_texture_none == 0
                && compiled_filter.hand_flags_all == 0
                && compiled_filter.hand_flags_none == 0
                && compiled_filter.br_stage_mask == 0
                && !compiled_filter.has_any_stack_filter
                && !need_dec_stacks
                && spec.min_stack_bb.is_none()
                && spec.max_stack_bb.is_none()
                && spec.min_stage_x.is_none()
                && spec.max_stage_x.is_none()
                && spec.min_pot_bb.is_none()
                && spec.max_pot_bb.is_none()
                && spec.min_won_bb.is_none()
                && spec.min_lost_bb.is_none()
                && spec.min_abs_net_bb.is_none()
                && spec.min_invested_bb.is_none()
                && spec.max_invested_bb.is_none()
                && spec.pot_types.is_empty()
                && spec.flop_players == FlopPlayersFilter::Any
                && spec.allin_preflop == TriFilter::Any
                && spec.saw_flop == TriFilter::Any
                && spec.went_to_sd == TriFilter::Any
                && !spec.vpip_only
                && !spec.busted_only
                && spec.stas_tags.is_empty()
                && spec.spot_stat_spec.is_none();
            let guaranteed_live_pool_seats: u64 = if collect_index && pool_unfiltered {
                matching_segs
                    .iter()
                    .filter_map(|&(_, seg)| {
                        let hdr = seg.header();
                        if has_tombstones && hdr.upload_id == 0 {
                            return None;
                        }
                        if compiled_filter.room_mask != 0
                            && (hdr.room_mask == 0
                                || (hdr.room_mask & !compiled_filter.room_mask) != 0)
                        {
                            return None;
                        }
                        Some(hdr.n_player_hands)
                    })
                    .sum()
            } else {
                0
            };
            let pool_collect_index =
                collect_index && guaranteed_live_pool_seats <= MAX_CACHED_POT_HANDS as u64;
            if collect_index && !pool_collect_index {
                total_cached_hands.store(MAX_CACHED_POT_HANDS, AtomicOrdering::Relaxed);
            }

            // Wave 4 unified flat parallel worklist for hot Pool segments (`hand_seats_hot.bin` +
            // `pot_meta.bin`), covering BOTH `by_hand_strength: false` AND `by_hand_strength: true`!
            // - Pass A (`HandRange`, 16K-hand chunks): zero-Zstd sequential scan + per-hand delta batching
            //   for all sections plus `hand_strength_unknown` on the ~95% of seats without postflop hole cards.
            // - Pass B (`StrengthSeg`, overlapped in the SAME Rayon worklist when `by_hand_strength: true`):
            //   filtered `player_hands.zst` scan rejecting ~82% (`hole_len < 2`) in 1 cycle and ~95% overall
            //   before classifying `by_hand_strength` ONLY for seats reaching the target street.
            enum HotPoolTask {
                HandRange {
                    hot_idx: usize,
                    h_start: usize,
                    h_end: usize,
                },
                StrengthSeg {
                    hot_idx: usize,
                    hs_street: HandStrengthStreet,
                },
            }

            let mut hot_total_opt: Option<Box<ReportState>> = None;
            let remaining_segs: Vec<(u32, &SegmentReader)> = if can_use_pot_meta
                && !has_overlays
                && !pool_collect_index
                && matching_segs.iter().any(|(_, s)| s.has_hand_seats_hot())
            {
                let probed: Result<
                    Vec<(
                        u32,
                        &SegmentReader,
                        Option<pot_meta_sidecar::PotMetaSegment>,
                    )>,
                > = stats_pool().install(|| {
                    matching_segs
                        .into_par_iter()
                        .map(|(seg_idx, seg)| {
                            if pot_poll_cancel(&cancel_flag, cancel) {
                                return Err(crate::error::StatsError::Cancelled);
                            }
                            let meta_opt = if seg.has_hand_seats_hot() {
                                pot_meta_sidecar::load_or_build_pot_meta(
                                    seg,
                                    allow_build_meta,
                                    Some(&cancel_flag),
                                )
                            } else {
                                None
                            };
                            Ok((seg_idx, seg, meta_opt))
                        })
                        .collect()
                });
                let probed = probed?;
                let mut hot_segs: Vec<(u32, &SegmentReader, pot_meta_sidecar::PotMetaSegment)> =
                    Vec::new();
                let mut fallback_segs: Vec<(u32, &SegmentReader)> = Vec::new();
                for (seg_idx, seg, meta_opt) in probed {
                    if let Some(meta) = meta_opt {
                        if seg.hand_seats_hot().is_some() {
                            hot_segs.push((seg_idx, seg, meta));
                            continue;
                        }
                    }
                    fallback_segs.push((seg_idx, seg));
                }

                if !hot_segs.is_empty() {
                    used_hand_seats_hot.store(true, AtomicOrdering::Relaxed);
                    const HOT_HAND_CHUNK: usize = 16_384;
                    let mut tasks: Vec<HotPoolTask> = Vec::with_capacity(hot_segs.len() * 6);
                    for (hot_idx, (_, seg, _)) in hot_segs.iter().enumerate() {
                        if let Some(hs_street) = strength_street_opt {
                            tasks.push(HotPoolTask::StrengthSeg { hot_idx, hs_street });
                        }
                        let n_hands = seg.hands().len();
                        if n_hands > HOT_HAND_CHUNK + (HOT_HAND_CHUNK / 2) {
                            let mut hs = 0usize;
                            while hs < n_hands {
                                let he = (hs + HOT_HAND_CHUNK).min(n_hands);
                                tasks.push(HotPoolTask::HandRange {
                                    hot_idx,
                                    h_start: hs,
                                    h_end: he,
                                });
                                hs = he;
                            }
                        } else if n_hands > 0 {
                            tasks.push(HotPoolTask::HandRange {
                                hot_idx,
                                h_start: 0,
                                h_end: n_hands,
                            });
                        }
                    }

                    let hot_st = stats_pool().install(|| {
                        tasks
                            .into_par_iter()
                            .try_fold(
                                || {
                                    (
                                        ReportState::new_boxed_with_summary(
                                            n_stack_buckets,
                                            n_pot_buckets,
                                            false,
                                            summary_from_by_pos,
                                        ),
                                        Vec::<PlayerHandRec>::new(),
                                        Vec::<u8>::new(),
                                    )
                                },
                                |(mut st, mut blk_buf, mut ph_raw_buf), task| -> Result<_> {
                                    match task {
                                        HotPoolTask::HandRange {
                                            hot_idx,
                                            h_start,
                                            h_end,
                                        } => {
                                            let (seg_idx, seg, ref meta) = hot_segs[hot_idx];
                                            if let Some(hot) = seg.hand_seats_hot() {
                                                eval_hot_pot_meta_hand_range(
                                                    seg_idx,
                                                    seg,
                                                    seg.hands(),
                                                    &hot,
                                                    meta,
                                                    h_start,
                                                    h_end,
                                                    spec,
                                                    &compiled_filter,
                                                    large_matcher.as_ref(),
                                                    stage_base.as_ref(),
                                                    has_tombstones,
                                                    &tombstoned,
                                                    req_pf_flags,
                                                    required_stas_mask,
                                                    allin_mode,
                                                    strength_street_opt,
                                                    &stack_edges,
                                                    &pot_edges,
                                                    sample_cap,
                                                    top_cap,
                                                    &total_cached_hands,
                                                    &cancel_flag,
                                                    cancel,
                                                    &mut st,
                                                )?;
                                            }
                                        }
                                        HotPoolTask::StrengthSeg { hot_idx, hs_street } => {
                                            let (_, seg, ref meta) = hot_segs[hot_idx];
                                            eval_hot_pot_meta_strength_scan(
                                                seg,
                                                seg.hands(),
                                                meta,
                                                hs_street,
                                                spec,
                                                &compiled_filter,
                                                large_matcher.as_ref(),
                                                stage_base.as_ref(),
                                                has_tombstones,
                                                &tombstoned,
                                                req_pf_flags,
                                                required_stas_mask,
                                                allin_mode,
                                                sample_cap,
                                                &cancel_flag,
                                                cancel,
                                                &mut blk_buf,
                                                &mut ph_raw_buf,
                                                &mut st,
                                            )?;
                                        }
                                    }
                                    Ok((st, blk_buf, ph_raw_buf))
                                },
                            )
                            .map(|res| res.map(|(st, _, _)| st))
                            .try_reduce(
                                || {
                                    ReportState::new_boxed_with_summary(
                                        n_stack_buckets,
                                        n_pot_buckets,
                                        false,
                                        summary_from_by_pos,
                                    )
                                },
                                |mut a, b| {
                                    a.merge(b, sample_cap, top_cap);
                                    Ok(a)
                                },
                            )
                    })?;
                    hot_total_opt = Some(hot_st);
                }
                fallback_segs
            } else {
                matching_segs
            };

            if remaining_segs.is_empty() {
                hot_total_opt.unwrap_or_else(|| {
                    ReportState::new_boxed_with_summary(
                        n_stack_buckets,
                        n_pot_buckets,
                        pool_collect_index,
                        summary_from_by_pos,
                    )
                })
            } else {
            let n_matching_segs = remaining_segs.len();
            let sub_split_hot =
                n_matching_segs < stats_pool().current_num_threads().saturating_mul(2);
            let mut rem_total = stats_pool().install(|| {
                remaining_segs
                    .into_par_iter()
                    .try_fold(
                        || {
                            (
                                ReportState::new_boxed_with_summary(
                                    n_stack_buckets,
                                    n_pot_buckets,
                                    pool_collect_index,
                                    summary_from_by_pos,
                                ),
                                Vec::<PlayerHandRec>::with_capacity(4096),
                                Vec::<u8>::new(),
                                Vec::<PlayerHandRec>::new(),
                                Vec::<EventV2Rec>::new(),
                                Vec::<u8>::new(),
                                None::<crate::vm::HandScratch>,
                            )
                        },
                        |(
                            mut st,
                            mut blk_buf,
                            mut ph_raw_buf,
                            mut pending,
                            mut ev_buf,
                            mut ev_comp_buf,
                            mut spot_scratch,
                        ),
                         (seg_idx, seg)|
                         -> Result<_> {
                            if pot_poll_cancel(&cancel_flag, cancel) {
                                return Err(crate::error::StatsError::Cancelled);
                            }
                            let hands = seg.hands();
                            let is_v2 = seg.is_v2();

                            // Path A: Zero-event `pot_meta.bin` fast path (no `events.zst` decompression!).
                            // When no overlays/hand-strength/cached-index hole cards are needed AND
                            // `hand_seats_hot.bin` is available, scans ZERO `events.zst` AND ZERO `player_hands.zst`!
                            if can_use_pot_meta {
                                let meta_opt = pot_meta_sidecar::load_or_build_pot_meta(
                                    seg,
                                    allow_build_meta,
                                    Some(&cancel_flag),
                                );
                                if pot_poll_cancel(&cancel_flag, cancel) {
                                    return Err(crate::error::StatsError::Cancelled);
                                }
                                if let Some(meta) = meta_opt {
                                    let can_use_hot_seats = !has_overlays
                                        && strength_street_opt.is_none()
                                        && (!pool_collect_index
                                            || total_cached_hands.load(AtomicOrdering::Relaxed)
                                                >= MAX_CACHED_POT_HANDS);
                                    if can_use_hot_seats {
                                        if let Some(hot) = seg.hand_seats_hot() {
                                            used_hand_seats_hot.store(true, AtomicOrdering::Relaxed);
                                            if pool_collect_index {
                                                st.index_overflowed = true;
                                                st.cached_hands.clear();
                                            }
                                            if sub_split_hot && hands.len() >= 32_768 {
                                                let chunk_sz =
                                                    (hands.len() / 4).clamp(8_192, 32_768);
                                                let ranges: Vec<(usize, usize)> = (0..hands.len())
                                                    .step_by(chunk_sz)
                                                    .map(|s| (s, (s + chunk_sz).min(hands.len())))
                                                    .collect();
                                                let seg_st = ranges
                                                    .into_par_iter()
                                                    .try_fold(
                                                        || {
                                                            ReportState::new_boxed_with_summary(
                                                                n_stack_buckets,
                                                                n_pot_buckets,
                                                                false,
                                                                summary_from_by_pos,
                                                            )
                                                        },
                                                        |mut sub_st, (hs, he)| -> Result<_> {
                                                            eval_hot_pot_meta_hand_range(
                                                                seg_idx,
                                                                seg,
                                                                hands,
                                                                &hot,
                                                                &meta,
                                                                hs,
                                                                he,
                                                                spec,
                                                                &compiled_filter,
                                                                large_matcher.as_ref(),
                                                                stage_base.as_ref(),
                                                                has_tombstones,
                                                                &tombstoned,
                                                                req_pf_flags,
                                                                required_stas_mask,
                                                                allin_mode,
                                                                None,
                                                                &stack_edges,
                                                                &pot_edges,
                                                                sample_cap,
                                                                top_cap,
                                                                &total_cached_hands,
                                                                &cancel_flag,
                                                                cancel,
                                                                &mut sub_st,
                                                            )?;
                                                            Ok(sub_st)
                                                        },
                                                    )
                                                    .try_reduce(
                                                        || {
                                                            ReportState::new_boxed_with_summary(
                                                                n_stack_buckets,
                                                                n_pot_buckets,
                                                                false,
                                                                summary_from_by_pos,
                                                            )
                                                        },
                                                        |mut a, b| {
                                                            a.merge(b, sample_cap, top_cap);
                                                            Ok(a)
                                                        },
                                                    )?;
                                                st.merge(seg_st, sample_cap, top_cap);
                                            } else {
                                                eval_hot_pot_meta_hand_range(
                                                    seg_idx,
                                                    seg,
                                                    hands,
                                                    &hot,
                                                    &meta,
                                                    0,
                                                    hands.len(),
                                                    spec,
                                                    &compiled_filter,
                                                    large_matcher.as_ref(),
                                                    stage_base.as_ref(),
                                                    has_tombstones,
                                                    &tombstoned,
                                                    req_pf_flags,
                                                    required_stas_mask,
                                                    allin_mode,
                                                    None,
                                                    &stack_edges,
                                                    &pot_edges,
                                                    sample_cap,
                                                    top_cap,
                                                    &total_cached_hands,
                                                    &cancel_flag,
                                                    cancel,
                                                    &mut st,
                                                )?;
                                            }
                                            return Ok((
                                                st,
                                                blk_buf,
                                                ph_raw_buf,
                                                pending,
                                                ev_buf,
                                                ev_comp_buf,
                                                spot_scratch,
                                            ));
                                        }
                                    }
                                    let mut ev_cursor = EventSuperchunkCursor::new(seg);
                                    let mut stream_err: Option<crate::error::StatsError> = None;
                                    seg.for_each_player_block_bulk_cancellable(
                                        Some(&cancel_flag),
                                        &mut blk_buf,
                                        &mut ph_raw_buf,
                                        |blk| {
                                            if stream_err.is_some() {
                                                return;
                                            }
                                            if pot_poll_cancel(&cancel_flag, cancel) {
                                                stream_err =
                                                    Some(crate::error::StatsError::Cancelled);
                                                return;
                                            }
                                            for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                                if (idx_b & 63) == 0
                                                    && pot_poll_cancel(&cancel_flag, cancel)
                                                {
                                                    stream_err =
                                                        Some(crate::error::StatsError::Cancelled);
                                                    return;
                                                }
                                                if has_tombstones
                                                    && tombstoned.contains(&raw_rec.upload_id)
                                                {
                                                    continue;
                                                }
                                                if let Some(ref m) = large_matcher {
                                                    if !m.contains_player(raw_rec.player_id) {
                                                        continue;
                                                    }
                                                }
                                                if req_pf_flags != 0
                                                    && (raw_rec.preflop_flags & req_pf_flags)
                                                        != req_pf_flags
                                                {
                                                    continue;
                                                }
                                                let h_idx = raw_rec.hand_local_idx as usize;
                                                let Some(hand) = hands.get(h_idx) else {
                                                    continue;
                                                };
                                                if has_tombstones
                                                    && tombstoned.contains(&hand.upload_id)
                                                {
                                                    continue;
                                                }
                                                if let Some(ref m) = large_matcher {
                                                    if !m.matches(
                                                        raw_rec.player_id,
                                                        hand.timestamp_utc,
                                                    ) {
                                                        continue;
                                                    }
                                                }
                                                if !compiled_filter
                                                    .matches_hand_non_card(hand, &raw_rec)
                                                {
                                                    continue;
                                                }
                                                let mut rec = raw_rec;
                                                if has_overlays {
                                                    overlays.apply(&mut rec);
                                                    if compiled_filter.only_with_hole_cards
                                                        && rec.hole_len == 0
                                                    {
                                                        continue;
                                                    }
                                                }
                                                if !passes_cheap_prefilter(hand, &rec, spec) {
                                                    continue;
                                                }
                                                let a = if let Some(a_fast) =
                                                    analyze_seat_from_pot_meta(
                                                        hand,
                                                        &rec,
                                                        &meta,
                                                        h_idx,
                                                        spec.stack_basis,
                                                        strength_street_opt,
                                                    )
                                                {
                                                    a_fast
                                                } else {
                                                    let events = match ev_cursor.read_for_hand(
                                                        hand,
                                                        rec.hand_local_idx,
                                                        0,
                                                        0,
                                                        || pot_poll_cancel(&cancel_flag, cancel),
                                                    ) {
                                                        Ok(ev) => ev,
                                                        Err(e) => {
                                                            stream_err = Some(e);
                                                            return;
                                                        }
                                                    };
                                                    analyze_hand(
                                                        hand,
                                                        &rec,
                                                        events,
                                                        spec.stack_basis,
                                                        allin_mode,
                                                        strength_street_opt,
                                                    )
                                                };
                                                st.scanned += 1;
                                                if passes_full_spec(&a, spec, required_stas_mask)
                                                    && passes_stage_x_filter(
                                                        stage_base.as_ref(),
                                                        seg,
                                                        hand,
                                                        &rec,
                                                        &a,
                                                        spec,
                                                    )
                                                {
                                                    record_matched_hand(
                                                        &mut st,
                                                        &total_cached_hands,
                                                        seg_idx,
                                                        hand,
                                                        &rec,
                                                        &a,
                                                        spec,
                                                        &stack_edges,
                                                        &pot_edges,
                                                        sample_cap,
                                                        top_cap,
                                                    );
                                                }
                                            }
                                        },
                                    )?;
                                    if let Some(e) = stream_err {
                                        return Err(e);
                                    }
                                    return Ok((
                                        st,
                                        blk_buf,
                                        ph_raw_buf,
                                        pending,
                                        ev_buf,
                                        ev_comp_buf,
                                        spot_scratch,
                                    ));
                                }
                            }

                            // Path B: Superchunk event-block-ordered single-pass `analyze_hand_shared` via `hand_players_index()`.
                            if let Some((hp_offsets, hp_positions)) = seg.hand_players_index() {
                                if seg.header().n_player_hands <= 1_000_000 {
                                    let players_len = read_all_player_hands_bulk_into(
                                        seg,
                                        Some(&cancel_flag),
                                        &mut blk_buf,
                                        &mut ph_raw_buf,
                                        &mut pending,
                                    )?;
                                    let players_buf = &pending[..players_len];
                                    let n_blocks = seg.event_block_count();
                                    let mut seat_recs: Vec<PlayerHandRec> = Vec::with_capacity(16);
                                    let mut blk_idx = 0usize;
                                    while blk_idx < n_blocks {
                                        if pot_poll_cancel(&cancel_flag, cancel) {
                                            return Err(crate::error::StatsError::Cancelled);
                                        }
                                        let super_opt = if is_v2 {
                                            seg.read_event_superchunk_raw(
                                                blk_idx,
                                                POOL_EVENT_SUPERCHUNK_BLOCKS,
                                                &mut ev_comp_buf,
                                            )?
                                        } else {
                                            None
                                        };
                                        let (end_blk, base_file_off, comp_len) = match super_opt {
                                            Some((eb, boff, clen)) if eb > blk_idx => {
                                                (eb, boff, clen)
                                            }
                                            _ => ((blk_idx + 1).min(n_blocks), 0, 0),
                                        };
                                        let comp_slice = &ev_comp_buf[..comp_len];
                                        for cur_b in blk_idx..end_blk {
                                            if pot_poll_cancel(&cancel_flag, cancel) {
                                                return Err(crate::error::StatsError::Cancelled);
                                            }
                                            let Some((h_start, h_end)) =
                                                seg.event_block_hand_range(cur_b)
                                            else {
                                                continue;
                                            };
                                            let mut blk_loaded = false;
                                            let mut base_ev_off = 0u64;
                                            let mut ev_len = 0usize;
                                            for h_idx in h_start..h_end {
                                                if ((h_idx - h_start) & 63) == 0
                                                    && pot_poll_cancel(&cancel_flag, cancel)
                                                {
                                                    return Err(crate::error::StatsError::Cancelled);
                                                }
                                                let hand = &hands[h_idx];
                                                if has_tombstones
                                                    && tombstoned.contains(&hand.upload_id)
                                                {
                                                    continue;
                                                }
                                                seat_recs.clear();
                                                let p_start = hp_offsets[h_idx] as usize;
                                                let p_end = hp_offsets[h_idx + 1] as usize;
                                                for &pos in
                                                    hp_positions.get(p_start..p_end).unwrap_or(&[])
                                                {
                                                    let Some(&raw_rec) =
                                                        players_buf.get(pos as usize)
                                                    else {
                                                        continue;
                                                    };
                                                    if has_tombstones
                                                        && tombstoned.contains(&raw_rec.upload_id)
                                                    {
                                                        continue;
                                                    }
                                                    if let Some(ref m) = large_matcher {
                                                        if !m.matches(
                                                            raw_rec.player_id,
                                                            hand.timestamp_utc,
                                                        ) {
                                                            continue;
                                                        }
                                                    }
                                                    if req_pf_flags != 0
                                                        && (raw_rec.preflop_flags & req_pf_flags)
                                                            != req_pf_flags
                                                    {
                                                        continue;
                                                    }
                                                    if !compiled_filter
                                                        .matches_hand_non_card(hand, &raw_rec)
                                                    {
                                                        continue;
                                                    }
                                                    let mut rec = raw_rec;
                                                    if has_overlays {
                                                        overlays.apply(&mut rec);
                                                        if compiled_filter.only_with_hole_cards
                                                            && rec.hole_len == 0
                                                        {
                                                            continue;
                                                        }
                                                    }
                                                    if !passes_cheap_prefilter(hand, &rec, spec) {
                                                        continue;
                                                    }
                                                    seat_recs.push(rec);
                                                }
                                                if seat_recs.is_empty() {
                                                    continue;
                                                }
                                                let events: &[EventV2Rec] = if hand.event_count == 0
                                                {
                                                    &[]
                                                } else if !is_v2 {
                                                    seg.hand_events(hand)
                                                } else {
                                                    if !blk_loaded {
                                                        let loaded = if comp_len > 0 {
                                                            seg.decompress_event_block_from_superchunk(
                                                                cur_b,
                                                                base_file_off,
                                                                comp_slice,
                                                                &mut ev_buf,
                                                            )?
                                                        } else {
                                                            seg.read_event_block_into(
                                                                cur_b,
                                                                &mut ev_buf,
                                                            )?
                                                        };
                                                        if let Some((_, _, boff, len)) = loaded {
                                                            base_ev_off = boff;
                                                            ev_len = len;
                                                        }
                                                        blk_loaded = true;
                                                    }
                                                    let rs = hand
                                                        .event_offset
                                                        .saturating_sub(base_ev_off)
                                                        as usize;
                                                    let re =
                                                        rs.saturating_add(hand.event_count as usize);
                                                    ev_buf[..ev_len].get(rs..re).unwrap_or(&[])
                                                };
                                                let shared = analyze_hand_shared(hand, events);
                                                for rec in &seat_recs {
                                                    if need_dec_stacks
                                                        && !crate::vm::hand_matches_decision_stacks(
                                                            hand,
                                                            rec,
                                                            events,
                                                            &compiled_filter,
                                                        )
                                                    {
                                                        continue;
                                                    }
                                                    st.scanned += 1;
                                                    let a = analyze_seat_from_shared(
                                                        hand,
                                                        rec,
                                                        &shared,
                                                        events,
                                                        spec.stack_basis,
                                                        allin_mode,
                                                        strength_street_opt,
                                                    );
                                                    if passes_full_spec(
                                                        &a,
                                                        spec,
                                                        required_stas_mask,
                                                    ) && passes_stage_x_filter(
                                                        stage_base.as_ref(),
                                                        seg,
                                                        hand,
                                                        rec,
                                                        &a,
                                                        spec,
                                                    ) && passes_spot_stat(
                                                        spot_rt.as_ref(),
                                                        &mut spot_scratch,
                                                        hand,
                                                        rec,
                                                        events,
                                                    ) {
                                                        record_matched_hand(
                                                            &mut st,
                                                            &total_cached_hands,
                                                            seg_idx,
                                                            hand,
                                                            rec,
                                                            &a,
                                                            spec,
                                                            &stack_edges,
                                                            &pot_edges,
                                                            sample_cap,
                                                            top_cap,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                        blk_idx = end_blk;
                                    }
                                    return Ok((
                                        st,
                                        blk_buf,
                                        ph_raw_buf,
                                        pending,
                                        ev_buf,
                                        ev_comp_buf,
                                        spot_scratch,
                                    ));
                                }
                            }

                            // Path C: Fallback for segments without `hand_players_index` or > 1M player_hands.
                            let mut ev_cursor = EventSuperchunkCursor::new(seg);
                            let mut flush_err: Option<crate::error::StatsError> = None;
                            pending.clear();

                            let flush_pending = |pending: &mut Vec<PlayerHandRec>,
                                                 st: &mut ReportState,
                                                 ev_cursor: &mut EventSuperchunkCursor<'_>,
                                                 spot_scratch: &mut Option<crate::vm::HandScratch>,
                                                 flush_err: &mut Option<crate::error::StatsError>| {
                                if pending.is_empty() || flush_err.is_some() {
                                    pending.clear();
                                    return;
                                }
                                pending.sort_unstable_by_key(|r| r.hand_local_idx);
                                let last_b = pending
                                    .last()
                                    .map_or(0, |r| seg.event_block_for_hand_idx(r.hand_local_idx));
                                let total_p = pending.len();
                                let mut idx_p = 0usize;
                                while idx_p < total_p {
                                    if (idx_p & 63) == 0 && pot_poll_cancel(&cancel_flag, cancel) {
                                        *flush_err = Some(crate::error::StatsError::Cancelled);
                                        break;
                                    }
                                    let h_local = pending[idx_p].hand_local_idx;
                                    let mut g_end = idx_p + 1;
                                    while g_end < total_p && pending[g_end].hand_local_idx == h_local
                                    {
                                        g_end += 1;
                                    }
                                    let Some(hand) = hands.get(h_local as usize) else {
                                        idx_p = g_end;
                                        continue;
                                    };
                                    let events = match ev_cursor.read_for_hand(
                                        hand,
                                        h_local,
                                        total_p.saturating_sub(idx_p + 1),
                                        last_b,
                                        || pot_poll_cancel(&cancel_flag, cancel),
                                    ) {
                                        Ok(ev) => ev,
                                        Err(e) => {
                                            *flush_err = Some(e);
                                            break;
                                        }
                                    };
                                    if g_end - idx_p == 1 {
                                        let rec = &pending[idx_p];
                                        if need_dec_stacks
                                            && !crate::vm::hand_matches_decision_stacks(
                                                hand,
                                                rec,
                                                events,
                                                &compiled_filter,
                                            )
                                        {
                                            idx_p = g_end;
                                            continue;
                                        }
                                        st.scanned += 1;
                                        let a = analyze_hand(
                                            hand,
                                            rec,
                                            events,
                                            spec.stack_basis,
                                            allin_mode,
                                            strength_street_opt,
                                        );
                                        if passes_full_spec(&a, spec, required_stas_mask)
                                            && passes_stage_x_filter(
                                                stage_base.as_ref(),
                                                seg,
                                                hand,
                                                rec,
                                                &a,
                                                spec,
                                            )
                                            && passes_spot_stat(
                                                spot_rt.as_ref(),
                                                spot_scratch,
                                                hand,
                                                rec,
                                                events,
                                            )
                                        {
                                            record_matched_hand(
                                                st,
                                                &total_cached_hands,
                                                seg_idx,
                                                hand,
                                                rec,
                                                &a,
                                                spec,
                                                &stack_edges,
                                                &pot_edges,
                                                sample_cap,
                                                top_cap,
                                            );
                                        }
                                    } else {
                                        let shared = analyze_hand_shared(hand, events);
                                        for rec in &pending[idx_p..g_end] {
                                            if need_dec_stacks
                                                && !crate::vm::hand_matches_decision_stacks(
                                                    hand,
                                                    rec,
                                                    events,
                                                    &compiled_filter,
                                                )
                                            {
                                                continue;
                                            }
                                            st.scanned += 1;
                                            let a = analyze_seat_from_shared(
                                                hand,
                                                rec,
                                                &shared,
                                                events,
                                                spec.stack_basis,
                                                allin_mode,
                                                strength_street_opt,
                                            );
                                            if passes_full_spec(&a, spec, required_stas_mask)
                                                && passes_stage_x_filter(
                                                    stage_base.as_ref(),
                                                    seg,
                                                    hand,
                                                    rec,
                                                    &a,
                                                    spec,
                                                )
                                                && passes_spot_stat(
                                                    spot_rt.as_ref(),
                                                    spot_scratch,
                                                    hand,
                                                    rec,
                                                    events,
                                                )
                                            {
                                                record_matched_hand(
                                                    st,
                                                    &total_cached_hands,
                                                    seg_idx,
                                                    hand,
                                                    rec,
                                                    &a,
                                                    spec,
                                                    &stack_edges,
                                                    &pot_edges,
                                                    sample_cap,
                                                    top_cap,
                                                );
                                            }
                                        }
                                    }
                                    idx_p = g_end;
                                }
                                pending.clear();
                            };

                            seg.for_each_player_block_bulk_cancellable(
                                Some(&cancel_flag),
                                &mut blk_buf,
                                &mut ph_raw_buf,
                                |blk| {
                                    if flush_err.is_some() {
                                        return;
                                    }
                                    if pot_poll_cancel(&cancel_flag, cancel) {
                                        flush_err = Some(crate::error::StatsError::Cancelled);
                                        return;
                                    }
                                    for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                        if (idx_b & 63) == 0 && pot_poll_cancel(&cancel_flag, cancel)
                                        {
                                            flush_err = Some(crate::error::StatsError::Cancelled);
                                            return;
                                        }
                                        if has_tombstones && tombstoned.contains(&raw_rec.upload_id)
                                        {
                                            continue;
                                        }
                                        if let Some(ref m) = large_matcher {
                                            if !m.contains_player(raw_rec.player_id) {
                                                continue;
                                            }
                                        }
                                        if req_pf_flags != 0
                                            && (raw_rec.preflop_flags & req_pf_flags)
                                                != req_pf_flags
                                        {
                                            continue;
                                        }
                                        let Some(hand) = hands.get(raw_rec.hand_local_idx as usize)
                                        else {
                                            continue;
                                        };
                                        if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                            continue;
                                        }
                                        if let Some(ref m) = large_matcher {
                                            if !m.matches(raw_rec.player_id, hand.timestamp_utc) {
                                                continue;
                                            }
                                        }
                                        if !compiled_filter.matches_hand_non_card(hand, &raw_rec) {
                                            continue;
                                        }
                                        let mut rec = raw_rec;
                                        if has_overlays {
                                            overlays.apply(&mut rec);
                                            if compiled_filter.only_with_hole_cards
                                                && rec.hole_len == 0
                                            {
                                                continue;
                                            }
                                        }
                                        if !passes_cheap_prefilter(hand, &rec, spec) {
                                            continue;
                                        }
                                        if !is_v2 {
                                            let events = seg.hand_events(hand);
                                            if need_dec_stacks
                                                && !crate::vm::hand_matches_decision_stacks(
                                                    hand,
                                                    &rec,
                                                    events,
                                                    &compiled_filter,
                                                )
                                            {
                                                continue;
                                            }
                                            st.scanned += 1;
                                            let a = analyze_hand(
                                                hand,
                                                &rec,
                                                events,
                                                spec.stack_basis,
                                                allin_mode,
                                                strength_street_opt,
                                            );
                                            if passes_full_spec(&a, spec, required_stas_mask)
                                                && passes_stage_x_filter(
                                                    stage_base.as_ref(),
                                                    seg,
                                                    hand,
                                                    &rec,
                                                    &a,
                                                    spec,
                                                )
                                                && passes_spot_stat(
                                                    spot_rt.as_ref(),
                                                    &mut spot_scratch,
                                                    hand,
                                                    &rec,
                                                    events,
                                                )
                                            {
                                                record_matched_hand(
                                                    &mut st,
                                                    &total_cached_hands,
                                                    seg_idx,
                                                    hand,
                                                    &rec,
                                                    &a,
                                                    spec,
                                                    &stack_edges,
                                                    &pot_edges,
                                                    sample_cap,
                                                    top_cap,
                                                );
                                            }
                                        } else {
                                            pending.push(rec);
                                            if pending.len() >= ALL_PLAYERS_FLUSH_RECS {
                                                flush_pending(
                                                    &mut pending,
                                                    &mut st,
                                                    &mut ev_cursor,
                                                    &mut spot_scratch,
                                                    &mut flush_err,
                                                );
                                                if flush_err.is_some() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                },
                            )?;
                            flush_pending(
                                &mut pending,
                                &mut st,
                                &mut ev_cursor,
                                &mut spot_scratch,
                                &mut flush_err,
                            );
                            if let Some(e) = flush_err {
                                return Err(e);
                            }
                            Ok((
                                st,
                                blk_buf,
                                ph_raw_buf,
                                pending,
                                ev_buf,
                                ev_comp_buf,
                                spot_scratch,
                            ))
                        },
                    )
                    .map(|res| res.map(|(st, _, _, _, _, _, _)| st))
                    .try_reduce(
                        || {
                            ReportState::new_boxed_with_summary(
                                n_stack_buckets,
                                n_pot_buckets,
                                pool_collect_index,
                                summary_from_by_pos,
                            )
                        },
                        |mut a, b| {
                            a.merge(b, sample_cap, top_cap);
                            Ok(a)
                        },
                    )
            })?;
            if let Some(hot_st) = hot_total_opt {
                rem_total.merge(hot_st, sample_cap, top_cap);
            }
            rem_total
            }
        }
    };

    if pot_poll_cancel(&cancel_flag, cancel) {
        return Err(crate::error::StatsError::Cancelled);
    }

    let mtt_entries = match precomputed_mtt_entries {
        Some(cached) => cached,
        None if collect_mtt_inline => {
            let mut summary = aggregate_mtt_stubs(std::mem::take(&mut final_state.mtt_stubs));
            enrich_mtt_tournament_players(db, &mut summary);
            summary
        }
        None => compute_mtt_entries_with_tombstones(
            db,
            subject,
            &spec.filter,
            &tombstoned,
            cancel,
            stage_base.as_ref().map(|b| (spec, b)),
        )?,
    };

    let cached_index = if final_state.collect_index && !final_state.index_overflowed {
        Some(CachedPotHandIndex {
            hands: std::mem::take(&mut final_state.cached_hands),
        })
    } else {
        None
    };

    if used_hand_seats_hot.load(AtomicOrdering::Relaxed) && top_cap > 0 {
        hydrate_top_hand_hole_cards(db, &mut final_state);
    }

    let report = finalize_report(
        subject_label,
        t0.elapsed().as_secs_f64() * 1000.0,
        final_state,
        stack_edges,
        pot_edges,
        sample_cap,
        top_cap,
        &spec.sections,
        spec.hand_strength_street,
        mtt_entries,
    );
    Ok((report, cached_index))
}

/// Populate exact `hole_cards` on the final bounded top-K `PotTopHand` rows when the zero-Zstd
/// `hand_seats_hot.bin` fast path was used (reads only the <= few dozen unique winning hands!).
fn hydrate_top_hand_hole_cards(db: &Database, st: &mut ReportState) {
    let mut cache: HashMap<u64, Vec<PlayerHandRec>> = HashMap::new();
    let mut hydrate_buf = |buf: &mut TopHandBuf| {
        for row in &mut buf.items {
            let players = cache.entry(row.hand_uid).or_insert_with(|| {
                db.get_hand_summary_by_uid(row.hand_uid)
                    .ok()
                    .flatten()
                    .map(|(_, ps)| ps)
                    .unwrap_or_default()
            });
            if let Some(p) = players.iter().find(|p| p.seat_idx == row.seat_idx) {
                let hole_len = (p.hole_len as usize).min(p.hole_cards.len());
                row.hole_cards = format_card_bytes(&p.hole_cards[..hole_len]);
            }
        }
    };
    hydrate_buf(&mut st.top_won);
    hydrate_buf(&mut st.top_lost);
    hydrate_buf(&mut st.largest_pots);
    hydrate_buf(&mut st.biggest_ev_diff);
}

#[derive(Clone, Copy, Debug)]
struct MttHandStub {
    player_id: u64,
    room_id: u8,
    game_format: u8,
    buyin_cents: i32,
    buyin_usd_cents: i32,
    buyin_currency: u8,
    buyin_known: bool,
    tournament_hash: u64,
    timestamp_utc: i64,
    hand_uid: u64,
    starting_stack: Units,
    final_stack: Units,
    bb_units: Units,
    net_units: Units,
    ev_net_units: Units,
    went_to_sd: bool,
    in_exact_window: bool,
}

#[derive(Default, Clone, Copy)]
struct MttEntryStatsAcc {
    hands: u64,
    net_bb_sum: f64,
    ev_bb_sum: f64,
    nsd_bb_sum: f64,
}

impl MttEntryStatsAcc {
    #[inline]
    fn add(&mut self, s: &MttHandStub) {
        if s.bb_units <= 0 {
            return;
        }
        let bb = s.bb_units as f64;
        let net_bb = s.net_units as f64 / bb;
        let ev_bb = s.ev_net_units as f64 / bb;
        self.hands += 1;
        self.net_bb_sum += net_bb;
        self.ev_bb_sum += ev_bb;
        if !s.went_to_sd {
            self.nsd_bb_sum += net_bb;
        }
    }
}

#[inline]
fn ts_in_member_windows(
    windows: &std::collections::HashMap<u64, Vec<(Option<i64>, Option<i64>)>>,
    player_id: u64,
    ts: i64,
) -> bool {
    let Some(ranges) = windows.get(&player_id) else {
        return false;
    };
    ranges.iter().any(|&(lo, hi)| {
        lo.is_none_or(|min_t| ts >= min_t) && hi.is_none_or(|max_t| ts <= max_t)
    })
}

fn build_mtt_entry_slice(
    entries: &mut [(f64, i64, u64)],
    threshold_bb: f64,
    stats: MttEntryStatsAcc,
) -> MttEntrySlice {
    let (bb_per_100, ev_bb_per_100, nsd_bb_per_100) = if stats.hands > 0 {
        let hf = stats.hands as f64;
        (
            Some(round2(stats.net_bb_sum * 100.0 / hf)),
            Some(round2(stats.ev_bb_sum * 100.0 / hf)),
            Some(round2(stats.nsd_bb_sum * 100.0 / hf)),
        )
    } else {
        (None, None, None)
    };
    if entries.is_empty() {
        return MttEntrySlice {
            hands: stats.hands,
            bb_per_100,
            ev_bb_per_100,
            nsd_bb_per_100,
            ..MttEntrySlice::empty()
        };
    }
    let n = entries.len() as u64;
    let nf = n as f64;
    let mut sum = 0.0f64;
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    let mut late_reg_count = 0u64;
    for &(stack_bb, _, _) in entries.iter() {
        sum += stack_bb;
        if stack_bb < min_v {
            min_v = stack_bb;
        }
        if stack_bb > max_v {
            max_v = stack_bb;
        }
        if stack_bb < threshold_bb {
            late_reg_count += 1;
        }
    }
    let mean = sum / nf;
    let mut sq_diff_sum = 0.0f64;
    for &(stack_bb, _, _) in entries.iter() {
        let d = stack_bb - mean;
        sq_diff_sum += d * d;
    }
    let std_dev = (sq_diff_sum / nf).max(0.0).sqrt();

    entries.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
    let sample_hand_uids: Vec<u64> = entries
        .iter()
        .take(MTT_SAMPLE_HANDS_CAP)
        .map(|&(_, _, uid)| uid)
        .collect();

    MttEntrySlice {
        n,
        hands: stats.hands,
        bb_per_100,
        ev_bb_per_100,
        nsd_bb_per_100,
        mean_start_stack_bb: Some(round2(mean)),
        late_reg_pct: Some(round1(late_reg_count as f64 * 100.0 / nf)),
        late_reg_count,
        min_start_stack_bb: Some(round2(min_v)),
        max_start_stack_bb: Some(round2(max_v)),
        std_dev_bb: Some(round2(std_dev)),
        sample_hand_uids,
    }
}

/// Resolve identical-timestamp hand runs inside a single tournament using stack continuity
/// (`prev.final_stack == next.starting_stack` within `MTT_BUST_TOL_UNITS`).
fn resolve_same_timestamp_runs(group: &mut [MttHandStub]) {
    let len = group.len();
    let mut r_start = 0usize;
    while r_start < len {
        let ts = group[r_start].timestamp_utc;
        let mut r_end = r_start + 1;
        while r_end < len && group[r_end].timestamp_utc == ts {
            r_end += 1;
        }
        let run_len = r_end - r_start;
        if (2..=8).contains(&run_len) {
            let mut pos = r_start;
            let mut anchor: Option<Units> = if r_start > 0 {
                Some(group[r_start - 1].final_stack)
            } else {
                // Find a candidate head whose `starting_stack` is not produced by another hand in the run
                // and whose `final_stack` links to another hand in the run.
                let mut best_head = None;
                for i in r_start..r_end {
                    let has_pred = (r_start..r_end).any(|j| {
                        j != i
                            && group[j].final_stack > MTT_BUST_TOL_UNITS
                            && (group[i].starting_stack - group[j].final_stack).abs()
                                <= MTT_BUST_TOL_UNITS
                    });
                    let has_succ = (r_start..r_end).any(|j| {
                        j != i
                            && group[i].final_stack > MTT_BUST_TOL_UNITS
                            && (group[j].starting_stack - group[i].final_stack).abs()
                                <= MTT_BUST_TOL_UNITS
                    });
                    if !has_pred && has_succ {
                        best_head = Some(i);
                        break;
                    }
                }
                if let Some(h_idx) = best_head {
                    group.swap(r_start, h_idx);
                    pos = r_start + 1;
                    Some(group[r_start].final_stack)
                } else {
                    None
                }
            };
            while pos < r_end {
                if let Some(prev_fin) = anchor {
                    if prev_fin > MTT_BUST_TOL_UNITS {
                        if let Some(found) = (pos..r_end).find(|&j| {
                            (group[j].starting_stack - prev_fin).abs() <= MTT_BUST_TOL_UNITS
                        }) {
                            group.swap(pos, found);
                        }
                    }
                }
                anchor = Some(group[pos].final_stack);
                pos += 1;
            }
        }
        r_start = r_end;
    }
}

fn enrich_mtt_tournament_players(db: &Database, summary: &mut Option<MttEntriesSummary>) {
    let Some(mtt) = summary.as_mut() else {
        return;
    };
    if mtt.tournaments.is_empty() {
        return;
    }
    let mut pids: Vec<u64> = mtt
        .tournaments
        .iter()
        .map(|t| t.player_id)
        .filter(|&pid| pid != 0)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    if pids.is_empty() {
        return;
    }
    let names = db.player_names_batch(&pids);
    for row in &mut mtt.tournaments {
        if let Some((_, name)) = names.get(&row.player_id) {
            row.player_name = name.clone();
        }
    }
}

fn aggregate_mtt_stubs(mut stubs: Vec<MttHandStub>) -> Option<MttEntriesSummary> {
    if stubs.is_empty() {
        return None;
    }
    if stubs.len() >= 16_384 {
        stats_pool().install(|| {
            stubs.par_sort_unstable_by_key(|s| (s.player_id, s.hand_uid));
        });
    } else {
        stubs.sort_unstable_by_key(|s| (s.player_id, s.hand_uid));
    }
    stubs.dedup_by_key(|s| (s.player_id, s.hand_uid));

    let mut total_mtt_hands = 0u64;
    let mut missing_tournament_id_hands = 0u64;
    for s in &stubs {
        if s.in_exact_window {
            total_mtt_hands += 1;
            if s.tournament_hash == 0 {
                missing_tournament_id_hands += 1;
            }
        }
    }
    if total_mtt_hands == 0 {
        return None;
    }
    if missing_tournament_id_hands == total_mtt_hands {
        return Some(MttEntriesSummary {
            late_reg_threshold_bb: MTT_LATE_REG_THRESHOLD_BB,
            unique_tournaments: 0,
            tournaments_with_reentry: 0,
            total_reentries: 0,
            total_entries: 0,
            reentry_tourney_pct: None,
            reentry_rate_pct: None,
            avg_bullets: None,
            continuity_pct: None,
            missing_tournament_id_hands,
            needs_backfill: true,
            initial_entries: MttEntrySlice::empty(),
            reentries: MttEntrySlice::empty(),
            all_entries: MttEntrySlice::empty(),
            tournaments: Vec::new(),
            total_tournaments_count: 0,
        });
    }

    stubs.retain(|s| {
        s.tournament_hash != 0 && s.bb_units > 0 && s.starting_stack > 0 && s.timestamp_utc > 0
    });
    if stubs.len() >= 16_384 {
        stats_pool().install(|| {
            stubs.par_sort_unstable_by_key(|s| {
                (
                    s.player_id,
                    s.room_id,
                    s.tournament_hash,
                    s.timestamp_utc,
                    s.hand_uid,
                )
            });
        });
    } else {
        stubs.sort_unstable_by_key(|s| {
            (
                s.player_id,
                s.room_id,
                s.tournament_hash,
                s.timestamp_utc,
                s.hand_uid,
            )
        });
    }

    let mut initial_entries: Vec<(f64, i64, u64)> = Vec::new();
    let mut reentries: Vec<(f64, i64, u64)> = Vec::new();
    let mut all_entries: Vec<(f64, i64, u64)> = Vec::new();
    let mut initial_stats = MttEntryStatsAcc::default();
    let mut reentry_stats = MttEntryStatsAcc::default();
    let mut all_stats = MttEntryStatsAcc::default();
    let mut counted_tournaments_in_window = 0u64;
    let mut total_bullets_in_window = 0u64;
    let mut tournaments_with_reentry = 0u64;
    let mut total_transitions = 0u64;
    let mut good_transitions = 0u64;

    struct TourneyAcc {
        player_id: u64,
        room_id: u8,
        tournament_hash: u64,
        game_format: u8,
        buyin_cents: i32,
        buyin_usd_cents: i32,
        buyin_currency: u8,
        buyin_known: bool,
        hands: u64,
        entries: u32,
        reentries: u32,
        start_stack_bb: Option<f64>,
        max_stack_bb: Option<f64>,
        min_bb_units: i64,
        max_bb_units: i64,
        net_bb: f64,
        ev_bb: f64,
        hands_seq: Vec<(i64, Units, u64)>,
        player_groups: u32,
    }
    impl TourneyAcc {
        fn add_hand(&mut self, h: &MttHandStub) {
            self.hands += 1;
            if h.buyin_known && !self.buyin_known {
                self.buyin_cents = h.buyin_cents;
                self.buyin_usd_cents = h.buyin_usd_cents;
                self.buyin_currency = h.buyin_currency;
                self.buyin_known = true;
            }
            let bb_f = h.bb_units.max(1) as f64;
            let sb = h.starting_stack as f64 / bb_f;
            if self.start_stack_bb.is_none() {
                self.start_stack_bb = Some(round1(sb));
            }
            self.max_stack_bb = Some(self.max_stack_bb.map_or(sb, |m| m.max(sb)));
            self.min_bb_units = if self.min_bb_units == 0 {
                h.bb_units
            } else {
                self.min_bb_units.min(h.bb_units)
            };
            self.max_bb_units = self.max_bb_units.max(h.bb_units);
            self.net_bb += h.net_units as f64 / bb_f;
            self.ev_bb += h.ev_net_units as f64 / bb_f;
            self.hands_seq.push((h.timestamp_utc, h.bb_units, h.hand_uid));
        }
    }
    let mut tourney_map: std::collections::HashMap<(u64, u8, u64), TourneyAcc> =
        std::collections::HashMap::new();

    let mut g_start = 0usize;
    while g_start < stubs.len() {
        let key = (
            stubs[g_start].player_id,
            stubs[g_start].room_id,
            stubs[g_start].tournament_hash,
        );
        let mut g_end = g_start + 1;
        while g_end < stubs.len()
            && (
                stubs[g_end].player_id,
                stubs[g_end].room_id,
                stubs[g_end].tournament_hash,
            ) == key
        {
            g_end += 1;
        }
        let group = &mut stubs[g_start..g_end];
        resolve_same_timestamp_runs(group);

        let first = group[0];
        let mut had_reentry_in_window = false;
        let mut reentries_in_group = 0u64;
        let mut cur_bullet_is_reentry = false;
        let t_key = (first.player_id, first.room_id, first.tournament_hash);
        let tacc = tourney_map.entry(t_key).or_insert_with(|| TourneyAcc {
            player_id: first.player_id,
            room_id: first.room_id,
            tournament_hash: first.tournament_hash,
            game_format: first.game_format,
            buyin_cents: first.buyin_cents,
            buyin_usd_cents: first.buyin_usd_cents,
            buyin_currency: first.buyin_currency,
            buyin_known: first.buyin_known,
            hands: 0,
            entries: 0,
            reentries: 0,
            start_stack_bb: None,
            max_stack_bb: None,
            min_bb_units: 0,
            max_bb_units: 0,
            net_bb: 0.0,
            ev_bb: 0.0,
            hands_seq: Vec::new(),
            player_groups: 0,
        });
        tacc.player_groups += 1;

        if first.in_exact_window {
            let start_bb = first.starting_stack as f64 / first.bb_units as f64;
            initial_entries.push((start_bb, first.timestamp_utc, first.hand_uid));
            all_entries.push((start_bb, first.timestamp_utc, first.hand_uid));
            initial_stats.add(&first);
            all_stats.add(&first);
            tacc.entries += 1;
            tacc.add_hand(&first);
        }

        for i in 1..group.len() {
            let prev = group[i - 1];
            let cur = group[i];
            let is_reentry = prev.final_stack <= MTT_BUST_TOL_UNITS && cur.starting_stack > 0;
            let is_continuous =
                (cur.starting_stack - prev.final_stack).abs() <= MTT_BUST_TOL_UNITS;
            if is_reentry {
                cur_bullet_is_reentry = true;
            }
            if cur.in_exact_window {
                total_transitions += 1;
                if is_continuous || is_reentry {
                    good_transitions += 1;
                }
                if is_reentry {
                    let start_bb = cur.starting_stack as f64 / cur.bb_units as f64;
                    reentries.push((start_bb, cur.timestamp_utc, cur.hand_uid));
                    all_entries.push((start_bb, cur.timestamp_utc, cur.hand_uid));
                    had_reentry_in_window = true;
                    reentries_in_group += 1;
                    tacc.reentries += 1;
                    tacc.entries += 1;
                }
                if cur_bullet_is_reentry {
                    reentry_stats.add(&cur);
                } else {
                    initial_stats.add(&cur);
                }
                all_stats.add(&cur);
                tacc.add_hand(&cur);
            }
        }
        if first.in_exact_window || had_reentry_in_window {
            counted_tournaments_in_window += 1;
            total_bullets_in_window += 1 + reentries_in_group;
            if had_reentry_in_window {
                tournaments_with_reentry += 1;
            }
        }

        g_start = g_end;
    }

    let mut tournaments: Vec<MttTournamentRow> = tourney_map
        .into_values()
        .filter(|acc| acc.hands > 0)
        .map(|mut acc| {
            if acc.player_groups > 1 {
                acc.hands_seq.sort_unstable_by_key(|x| (x.0, x.2));
            }
            let first_ts = acc.hands_seq.first().map_or(0, |x| x.0);
            let last_ts = acc.hands_seq.last().map_or(0, |x| x.0);
            let first_hand_uid = acc.hands_seq.first().map_or(0, |x| x.2);
            let last_hand_uid = acc.hands_seq.last().map_or(0, |x| x.2);
            let n_seq = acc.hands_seq.len();
            let idx_pct = (n_seq * 3) / 4;
            let idx_last100 = n_seq.saturating_sub(100);
            let late_idx = if n_seq <= 1 {
                0
            } else {
                idx_pct.max(idx_last100).clamp(1, n_seq - 1)
            };
            let late_hand_uid = acc.hands_seq.get(late_idx).map_or(last_hand_uid, |x| x.2);

            MttTournamentRow {
                tournament_hash: acc.tournament_hash.to_string(),
                room_id: acc.room_id,
                room: Room::from_u8(acc.room_id).as_str().to_string(),
                player_id: acc.player_id,
                player_name: String::new(),
                game_format: acc.game_format,
                title: None,
                buyin_cents: if acc.buyin_known { acc.buyin_cents } else { 0 },
                buyin_usd_cents: if acc.buyin_known {
                    acc.buyin_usd_cents
                } else {
                    0
                },
                buyin_currency: if acc.buyin_known {
                    currency_code_str(acc.buyin_currency).to_string()
                } else {
                    String::new()
                },
                buyin_known: acc.buyin_known,
                first_ts,
                last_ts,
                hands: acc.hands,
                entries: acc.entries.max(acc.reentries + 1),
                reentries: acc.reentries,
                start_stack_bb: acc.start_stack_bb,
                max_stack_bb: acc.max_stack_bb.map(round1),
                min_bb_units: acc.min_bb_units,
                max_bb_units: acc.max_bb_units,
                net_bb: round2(acc.net_bb),
                ev_bb: round2(acc.ev_bb),
                first_hand_uid,
                last_hand_uid,
                late_hand_uid,
            }
        })
        .collect();
    tournaments.sort_by(|a, b| {
        b.first_ts
            .cmp(&a.first_ts)
            .then_with(|| b.last_ts.cmp(&a.last_ts))
            .then_with(|| b.first_hand_uid.cmp(&a.first_hand_uid))
            .then_with(|| a.player_id.cmp(&b.player_id))
    });
    let total_tournaments_count = tournaments.len() as u64;
    if tournaments.len() > 2_000 {
        tournaments.truncate(2_000);
    }

    let unique_tournaments = counted_tournaments_in_window;
    let total_reentries = reentries.len() as u64;
    let total_entries = total_bullets_in_window.max(all_entries.len() as u64);
    let (reentry_tourney_pct, reentry_rate_pct, avg_bullets) = if unique_tournaments > 0 {
        let tf = unique_tournaments as f64;
        (
            Some(round1(tournaments_with_reentry as f64 * 100.0 / tf)),
            Some(round1(total_reentries as f64 * 100.0 / tf)),
            Some(round2(total_entries as f64 / tf)),
        )
    } else {
        (None, None, None)
    };
    let continuity_pct = if total_transitions > 0 {
        Some(round1(
            good_transitions as f64 * 100.0 / total_transitions as f64,
        ))
    } else {
        None
    };

    Some(MttEntriesSummary {
        late_reg_threshold_bb: MTT_LATE_REG_THRESHOLD_BB,
        unique_tournaments,
        tournaments_with_reentry,
        total_reentries,
        total_entries,
        reentry_tourney_pct,
        reentry_rate_pct,
        avg_bullets,
        continuity_pct,
        missing_tournament_id_hands,
        needs_backfill: false,
        initial_entries: build_mtt_entry_slice(
            &mut initial_entries,
            MTT_LATE_REG_THRESHOLD_BB,
            initial_stats,
        ),
        reentries: build_mtt_entry_slice(&mut reentries, MTT_LATE_REG_THRESHOLD_BB, reentry_stats),
        all_entries: build_mtt_entry_slice(&mut all_entries, MTT_LATE_REG_THRESHOLD_BB, all_stats),
        tournaments,
        total_tournaments_count,
    })
}

/// Fast MTT re-entry & starting entry-stack metrics (never decompresses `events.zst` or `raw_blocks.zst`).
/// Computes for `SinglePlayer`, `Alias`, and `Cohort`; returns `Ok(None)` for `AllPlayers` / `RoomFilter`
/// or when no MTT/PKO/MysteryBounty hands match.
pub fn compute_mtt_entries(
    db: &Database,
    subject: &Subject,
    filter: &QueryFilter,
) -> Result<Option<MttEntriesSummary>> {
    let tombstoned = load_tombstoned_set(db)?;
    compute_mtt_entries_with_tombstones(db, subject, filter, &tombstoned, None, None)
}

fn compute_mtt_entries_with_tombstones(
    db: &Database,
    subject: &Subject,
    filter: &QueryFilter,
    tombstoned: &std::collections::HashSet<u32>,
    cancel: Option<&(dyn Fn() -> bool + Sync)>,
    stage: Option<(&PotReportSpec, &StageBaseStacks)>,
) -> Result<Option<MttEntriesSummary>> {
    let Some(members) = subject.explicit_members() else {
        return Ok(None);
    };
    if members.is_empty() || members.len() > MTT_STUBS_MEMBER_THRESHOLD {
        return Ok(None);
    }

    // Share all global filters with the main report. Only time has different
    // semantics here: collect a lookback, then count within each exact window.
    let mut compiled = filter.compile(subject);
    compiled.min_timestamp_utc = None;
    compiled.max_timestamp_utc = None;
    compiled.format_mask = if compiled.format_mask != 0 {
        compiled.format_mask & MTT_SELECTABLE_FORMAT_MASK
    } else if compiled.br_stage_mask != 0 {
        1u32 << (GameFormat::BattleRoyale as u8)
    } else {
        MTT_ALLOWED_FORMAT_MASK
    };
    if compiled.format_mask == 0 || compiled.impossible {
        return Ok(None);
    }
    let overlays = (compiled.only_with_hole_cards && db_has_live_overlays(db))
        .then(|| db.card_overlay_view());
    let global_min_ts = filter.min_timestamp_utc;
    let global_max_ts = filter.max_timestamp_utc;

    let mut member_windows: std::collections::HashMap<u64, Vec<(Option<i64>, Option<i64>)>> =
        std::collections::HashMap::new();
    let mut collect_members: Vec<(u64, Option<i64>, Option<i64>)> =
        Vec::with_capacity(members.len());
    for m in &members {
        let exact_lo = match (global_min_ts, m.min_timestamp_utc) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let exact_hi = match (global_max_ts, m.max_timestamp_utc) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let (Some(lo), Some(hi)) = (exact_lo, exact_hi) {
            if lo > hi {
                continue;
            }
        }
        member_windows
            .entry(m.player_id)
            .or_default()
            .push((exact_lo, exact_hi));
        let collect_lo = exact_lo.map(|lo| lo.saturating_sub(MTT_LOOKBACK_SECS));
        collect_members.push((m.player_id, collect_lo, exact_hi));
    }
    if collect_members.is_empty() {
        return Ok(None);
    }

    let has_tombstones = !tombstoned.is_empty();
    let mut seg_groups = Vec::new();
    for seg in db.segments() {
        let hdr = seg.header();
        if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
            continue;
        }
        if !compiled.segment_may_match(hdr) {
            continue;
        }
        let mut seg_members: Vec<(u64, Option<i64>, Option<i64>)> = Vec::new();
        for &(pid, collect_lo, collect_hi) in &collect_members {
            if let Some(lo) = collect_lo {
                if hdr.max_timestamp_utc < lo {
                    continue;
                }
            }
            if let Some(hi) = collect_hi {
                if hdr.min_timestamp_utc > hi {
                    continue;
                }
            }
            if seg.player_csr_entry(pid).is_some() {
                seg_members.push((pid, collect_lo, collect_hi));
            }
        }
        if !seg_members.is_empty() {
            seg_groups.push((seg, seg_members));
        }
    }
    if seg_groups.is_empty() {
        return Ok(None);
    }

    let cancel_flag = AtomicBool::new(false);
    let collect_seg = |seg: &pd_storage::SegmentReader,
                       seg_members: &[(u64, Option<i64>, Option<i64>)],
                       parallel_blocks: bool|
     -> Result<Vec<MttHandStub>> {
        let hands = seg.hands();
        let recs = seg.read_multi_player_hands_ephemeral_cancellable(
            seg_members,
            0,
            parallel_blocks,
            Some(&cancel_flag),
            |raw_rec, min_ts, max_ts| {
                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                    return false;
                }
                let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                    return false;
                };
                if has_tombstones && tombstoned.contains(&hand.upload_id) {
                    return false;
                }
                if !compiled.matches_hand_non_card(hand, raw_rec) {
                    return false;
                }
                if compiled.only_with_hole_cards && raw_rec.hole_len == 0 {
                    let mut rec = *raw_rec;
                    if let Some(view) = overlays {
                        view.apply(&mut rec);
                    }
                    if rec.hole_len == 0 {
                        return false;
                    }
                }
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
                true
            },
        )?;
        if recs.is_empty() {
            return Ok(Vec::new());
        }
        let th_slice = seg.tournament_hashes_slice();
        let need_events = stage.is_some() || compiled.has_decision_stack_filter();
        let pot_meta = if stage.is_some() && !compiled.has_decision_stack_filter() {
            pot_meta_sidecar::load_pot_meta(seg)
        } else {
            None
        };
        let mut ev_cursor = EventSuperchunkCursor::new(seg);
        let last_b = recs
            .last()
            .map_or(0, |r| seg.event_block_for_hand_idx(r.hand_local_idx));
        let total_recs = recs.len();
        let mut out = Vec::with_capacity(total_recs);
        for (idx_r, rec) in recs.into_iter().enumerate() {
            let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                continue;
            };
            if need_events {
                if let Some((spec, base)) = stage {
                    if !compiled.has_decision_stack_filter() {
                        if let Some(ref meta) = pot_meta {
                            if let Some(a) = analyze_seat_from_pot_meta(
                                hand,
                                &rec,
                                meta,
                                rec.hand_local_idx as usize,
                                spec.stack_basis,
                                None,
                            ) {
                                if !passes_stage_x_filter(Some(base), seg, hand, &rec, &a, spec) {
                                    continue;
                                }
                                let th = th_slice
                                    .and_then(|s| s.get(rec.hand_local_idx as usize).copied())
                                    .unwrap_or(0);
                                let in_exact = ts_in_member_windows(
                                    &member_windows,
                                    rec.player_id,
                                    hand.timestamp_utc,
                                );
                                out.push(MttHandStub {
                                    player_id: rec.player_id,
                                    room_id: hand.room_id,
                                    game_format: hand.format,
                                    buyin_cents: hand.buyin_cents,
                                    buyin_usd_cents: hand.buyin_usd_cents(),
                                    buyin_currency: hand.buyin_currency,
                                    buyin_known: hand.buyin_is_known(),
                                    tournament_hash: th,
                                    timestamp_utc: hand.timestamp_utc,
                                    hand_uid: hand.hand_uid,
                                    starting_stack: rec.starting_stack,
                                    final_stack: rec.starting_stack.saturating_add(rec.net_units),
                                    bb_units: hand.bb_units,
                                    net_units: rec.net_units,
                                    ev_net_units: rec.ev_net_units,
                                    went_to_sd: (rec.preflop_flags & pf_flags::WENT_TO_SD) != 0,
                                    in_exact_window: in_exact,
                                });
                                continue;
                            }
                        }
                    }
                }
                let events = ev_cursor.read_for_hand(
                    hand,
                    rec.hand_local_idx,
                    total_recs.saturating_sub(idx_r + 1),
                    last_b,
                    || pot_poll_cancel(&cancel_flag, cancel),
                )?;
                if compiled.has_decision_stack_filter()
                    && !crate::vm::hand_matches_decision_stacks(hand, &rec, events, &compiled)
                {
                    continue;
                }
                if let Some((spec, base)) = stage {
                    let a = analyze_hand(
                        hand,
                        &rec,
                        events,
                        spec.stack_basis,
                        spec.filter.allin_mode,
                        None,
                    );
                    if !passes_stage_x_filter(Some(base), seg, hand, &rec, &a, spec) {
                        continue;
                    }
                }
            }
            let th = th_slice
                .and_then(|s| s.get(rec.hand_local_idx as usize).copied())
                .unwrap_or(0);
            let in_exact = ts_in_member_windows(&member_windows, rec.player_id, hand.timestamp_utc);
            out.push(MttHandStub {
                player_id: rec.player_id,
                room_id: hand.room_id,
                game_format: hand.format,
                buyin_cents: hand.buyin_cents,
                buyin_usd_cents: hand.buyin_usd_cents(),
                buyin_currency: hand.buyin_currency,
                buyin_known: hand.buyin_is_known(),
                tournament_hash: th,
                timestamp_utc: hand.timestamp_utc,
                hand_uid: hand.hand_uid,
                starting_stack: rec.starting_stack,
                final_stack: rec.starting_stack.saturating_add(rec.net_units),
                bb_units: hand.bb_units,
                net_units: rec.net_units,
                ev_net_units: rec.ev_net_units,
                went_to_sd: (rec.preflop_flags & pf_flags::WENT_TO_SD) != 0,
                in_exact_window: in_exact,
            });
        }
        Ok(out)
    };

    let all_stubs: Vec<MttHandStub> = if seg_groups.len() <= 8 {
        let mut stubs = Vec::new();
        for (seg, seg_members) in seg_groups {
            if pot_poll_cancel(&cancel_flag, cancel) {
                return Err(crate::error::StatsError::Cancelled);
            }
            stubs.extend(collect_seg(seg, &seg_members, true)?);
        }
        stubs
    } else {
        stats_pool().install(|| {
            seg_groups
                .into_par_iter()
                .try_fold(Vec::<MttHandStub>::new, |mut acc, (seg, seg_members)| -> Result<_> {
                    if pot_poll_cancel(&cancel_flag, cancel) {
                        return Err(crate::error::StatsError::Cancelled);
                    }
                    acc.extend(collect_seg(seg, &seg_members, false)?);
                    Ok(acc)
                })
                .try_reduce(Vec::new, |mut a, mut b| {
                    a.append(&mut b);
                    Ok(a)
                })
        })?
    };

    let mut summary = aggregate_mtt_stubs(all_stubs);
    enrich_mtt_tournament_players(db, &mut summary);
    Ok(summary)
}

enum StageBaseStacks {
    ByPlayerTourney(std::collections::HashMap<(u64, u8, u64), Units>),
    ByTourney(std::collections::HashMap<(u8, u64), Units>),
}

impl StageBaseStacks {
    #[inline]
    fn get(&self, player_id: u64, room_id: u8, tournament_hash: u64) -> Option<Units> {
        if tournament_hash == 0 {
            return None;
        }
        match self {
            Self::ByPlayerTourney(m) => m.get(&(player_id, room_id, tournament_hash)).copied(),
            Self::ByTourney(m) => m.get(&(room_id, tournament_hash)).copied(),
        }
    }
}

#[inline]
fn passes_stage_x_filter(
    stage_base: Option<&StageBaseStacks>,
    seg: &pd_storage::SegmentReader,
    hand: &HandRec,
    rec: &PlayerHandRec,
    a: &AnalyzedHand,
    spec: &PotReportSpec,
) -> bool {
    let Some(base) = stage_base else {
        return true;
    };
    if !GameFormat::from_u8(hand.format).is_tournament() || !seg.has_tournament_hashes() {
        return false;
    }
    let th = seg.tournament_hash(rec.hand_local_idx);
    let Some(s0) = base.get(rec.player_id, hand.room_id, th) else {
        return false;
    };
    if s0 <= 0 {
        return false;
    }
    let stage_x = a.avg_table_stack_units / (s0 as f64);
    if let Some(lo) = spec.min_stage_x {
        if stage_x < lo {
            return false;
        }
    }
    if let Some(hi) = spec.max_stage_x {
        if stage_x > hi {
            return false;
        }
    }
    true
}

/// Fast CSR/block pass computing the initial tournament stack `S₀` per tournament so the
/// `× Start` (`avg_table_stack / S₀`) filter works accurately across date-filtered windows,
/// late registrations, and rooms lacking HH tournament levels. Invoked ONLY when `min_stage_x`
/// or `max_stage_x` is set.
fn collect_stage_base_stacks(
    db: &Database,
    subject: &Subject,
    filter: &QueryFilter,
    tombstoned: &HashSet<u32>,
    cancel: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<StageBaseStacks> {
    let mut format_mask = ALL_TOURNEY_FORMAT_MASK;
    if !filter.game_formats.is_empty() {
        let mut req_fmt = 0u32;
        for &f in &filter.game_formats {
            let bit = f as u8;
            if bit < 32 {
                req_fmt |= 1u32 << bit;
            }
        }
        format_mask &= req_fmt;
    }
    let mut room_mask = 0u32;
    for &r in &filter.rooms {
        let bit = r as u8;
        if bit < 32 {
            room_mask |= 1u32 << bit;
        }
    }
    let mut impossible = format_mask == 0;
    if let Subject::RoomFilter(subj_rooms) = subject {
        let mut sm = 0u32;
        for &r in subj_rooms {
            let bit = r as u8;
            if bit < 32 {
                sm |= 1u32 << bit;
            }
        }
        if room_mask == 0 {
            room_mask = sm;
        } else if sm != 0 {
            room_mask &= sm;
            if room_mask == 0 {
                impossible = true;
            }
        }
    }
    let mut game_mask = 0u32;
    for &g in &filter.game_types {
        let bit = g as u8;
        if bit < 32 {
            game_mask |= 1u32 << bit;
        }
    }
    let has_tombstones = !tombstoned.is_empty();
    let cancel_flag = AtomicBool::new(false);

    let explicit_list = subject.explicit_members();
    if let Some(members) = explicit_list
        .as_ref()
        .filter(|ms| ms.len() <= LARGE_EXPLICIT_MEMBER_THRESHOLD)
    {
        if impossible || members.is_empty() {
            return Ok(StageBaseStacks::ByPlayerTourney(std::collections::HashMap::new()));
        }
        let global_min_ts = filter.min_timestamp_utc;
        let global_max_ts = filter.max_timestamp_utc;
        let mut collect_members: Vec<(u64, Option<i64>, Option<i64>)> = Vec::with_capacity(members.len());
        for m in members {
            let exact_lo = match (global_min_ts, m.min_timestamp_utc) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let exact_hi = match (global_max_ts, m.max_timestamp_utc) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            if let (Some(lo), Some(hi)) = (exact_lo, exact_hi) {
                if lo > hi {
                    continue;
                }
            }
            let collect_lo = exact_lo.map(|lo| lo.saturating_sub(MTT_LOOKBACK_SECS));
            collect_members.push((m.player_id, collect_lo, exact_hi));
        }
        if collect_members.is_empty() {
            return Ok(StageBaseStacks::ByPlayerTourney(std::collections::HashMap::new()));
        }

        let mut seg_groups = Vec::new();
        for seg in db.segments() {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                continue;
            }
            if hdr.n_hands == 0 || !seg.has_tournament_hashes() {
                continue;
            }
            if hdr.format_mask != 0 && (hdr.format_mask & format_mask) == 0 {
                continue;
            }
            if room_mask != 0 && hdr.room_mask != 0 && (hdr.room_mask & room_mask) == 0 {
                continue;
            }
            if game_mask != 0 && hdr.game_mask != 0 && (hdr.game_mask & game_mask) == 0 {
                continue;
            }
            let mut seg_members = Vec::new();
            for &(pid, collect_lo, collect_hi) in &collect_members {
                if let Some(lo) = collect_lo {
                    if hdr.max_timestamp_utc < lo {
                        continue;
                    }
                }
                if let Some(hi) = collect_hi {
                    if hdr.min_timestamp_utc > hi {
                        continue;
                    }
                }
                if seg.player_csr_entry(pid).is_some() {
                    seg_members.push((pid, collect_lo, collect_hi));
                }
            }
            if !seg_members.is_empty() {
                seg_groups.push((seg, seg_members));
            }
        }
        if seg_groups.is_empty() {
            return Ok(StageBaseStacks::ByPlayerTourney(std::collections::HashMap::new()));
        }

        type AccMap = std::collections::HashMap<(u64, u8, u64), (i64, u64, Units)>;
        let scan_seg = |seg: &pd_storage::SegmentReader,
                        seg_members: &[(u64, Option<i64>, Option<i64>)],
                        parallel_blocks: bool,
                        acc: &mut AccMap|
         -> Result<()> {
            let hands = seg.hands();
            let recs = seg.read_multi_player_hands_ephemeral_cancellable(
                seg_members,
                0,
                parallel_blocks,
                Some(&cancel_flag),
                |raw_rec, min_ts, max_ts| {
                    if raw_rec.starting_stack <= 0 {
                        return false;
                    }
                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                        return false;
                    }
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        return false;
                    };
                    if has_tombstones && tombstoned.contains(&hand.upload_id) {
                        return false;
                    }
                    if (format_mask & (1u32 << (hand.format & 31))) == 0 {
                        return false;
                    }
                    if room_mask != 0 && (room_mask & (1u32 << (hand.room_id & 31))) == 0 {
                        return false;
                    }
                    if game_mask != 0 && (game_mask & (1u32 << (hand.game_type & 31))) == 0 {
                        return false;
                    }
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
                    true
                },
            )?;
            for rec in recs {
                let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                    continue;
                };
                if hand.timestamp_utc <= 0 || hand.bb_units <= 0 {
                    continue;
                }
                let th = seg.tournament_hash(rec.hand_local_idx);
                if th == 0 {
                    continue;
                }
                let k = (rec.player_id, hand.room_id, th);
                let cand = (hand.timestamp_utc, hand.hand_uid, rec.starting_stack);
                acc.entry(k)
                    .and_modify(|cur| {
                        if (cand.0, cand.1) < (cur.0, cur.1) {
                            *cur = cand;
                        }
                    })
                    .or_insert(cand);
            }
            Ok(())
        };

        let merged: AccMap = if seg_groups.len() <= 8 {
            let mut acc = AccMap::new();
            for (seg, seg_members) in seg_groups {
                if pot_poll_cancel(&cancel_flag, cancel) {
                    return Err(crate::error::StatsError::Cancelled);
                }
                scan_seg(seg, &seg_members, true, &mut acc)?;
            }
            acc
        } else {
            stats_pool().install(|| {
                seg_groups
                    .into_par_iter()
                    .try_fold(AccMap::new, |mut acc, (seg, seg_members)| -> Result<AccMap> {
                        if pot_poll_cancel(&cancel_flag, cancel) {
                            return Err(crate::error::StatsError::Cancelled);
                        }
                        scan_seg(seg, &seg_members, false, &mut acc)?;
                        Ok(acc)
                    })
                    .try_reduce(AccMap::new, |mut a, b| {
                        for (k, cand) in b {
                            a.entry(k)
                                .and_modify(|cur| {
                                    if (cand.0, cand.1) < (cur.0, cur.1) {
                                        *cur = cand;
                                    }
                                })
                                .or_insert(cand);
                        }
                        Ok(a)
                    })
            })?
        };
        let mut out = std::collections::HashMap::with_capacity(merged.len());
        for (k, (_, _, stack)) in merged {
            out.insert(k, stack);
        }
        Ok(StageBaseStacks::ByPlayerTourney(out))
    } else {
        if impossible {
            return Ok(StageBaseStacks::ByTourney(std::collections::HashMap::new()));
        }
        let collect_lo = filter.min_timestamp_utc.map(|lo| lo.saturating_sub(MTT_LOOKBACK_SECS));
        let collect_hi = filter.max_timestamp_utc;
        let segs: Vec<_> = db
            .segments()
            .iter()
            .filter(|seg| {
                let hdr = seg.header();
                if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                    return false;
                }
                if hdr.n_hands == 0 || !seg.has_tournament_hashes() {
                    return false;
                }
                if hdr.format_mask != 0 && (hdr.format_mask & format_mask) == 0 {
                    return false;
                }
                if room_mask != 0 && hdr.room_mask != 0 && (hdr.room_mask & room_mask) == 0 {
                    return false;
                }
                if game_mask != 0 && hdr.game_mask != 0 && (hdr.game_mask & game_mask) == 0 {
                    return false;
                }
                if let Some(lo) = collect_lo {
                    if hdr.max_timestamp_utc < lo {
                        return false;
                    }
                }
                if let Some(hi) = collect_hi {
                    if hdr.min_timestamp_utc > hi {
                        return false;
                    }
                }
                true
            })
            .collect();
        if segs.is_empty() {
            return Ok(StageBaseStacks::ByTourney(std::collections::HashMap::new()));
        }

        // Hero seat first (matches player S0), then earliest hand, lowest seat.
        type TourneyMap = std::collections::HashMap<(u8, u64), (bool, i64, u64, u8, Units)>;
        let merged: TourneyMap = stats_pool().install(|| {
            segs.into_par_iter()
                .try_fold(
                    || (TourneyMap::new(), Vec::<PlayerHandRec>::with_capacity(4096)),
                    |(mut acc, mut blk_buf), seg| -> Result<_> {
                        if pot_poll_cancel(&cancel_flag, cancel) {
                            return Err(crate::error::StatsError::Cancelled);
                        }
                        let hands = seg.hands();
                        let mut loop_err: Option<crate::error::StatsError> = None;
                        seg.for_each_player_block_into_cancellable(Some(&cancel_flag), &mut blk_buf, |blk| {
                            if loop_err.is_some() {
                                return;
                            }
                            if pot_poll_cancel(&cancel_flag, cancel) {
                                loop_err = Some(crate::error::StatsError::Cancelled);
                                return;
                            }
                            for &raw_rec in blk {
                                if raw_rec.starting_stack <= 0 {
                                    continue;
                                }
                                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                    continue;
                                }
                                let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                    continue;
                                };
                                if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                    continue;
                                }
                                if hand.timestamp_utc <= 0 || hand.bb_units <= 0 {
                                    continue;
                                }
                                if (format_mask & (1u32 << (hand.format & 31))) == 0 {
                                    continue;
                                }
                                if room_mask != 0 && (room_mask & (1u32 << (hand.room_id & 31))) == 0 {
                                    continue;
                                }
                                if game_mask != 0 && (game_mask & (1u32 << (hand.game_type & 31))) == 0 {
                                    continue;
                                }
                                if let Some(lo) = collect_lo {
                                    if hand.timestamp_utc < lo {
                                        continue;
                                    }
                                }
                                if let Some(hi) = collect_hi {
                                    if hand.timestamp_utc > hi {
                                        continue;
                                    }
                                }
                                let th = seg.tournament_hash(raw_rec.hand_local_idx);
                                if th == 0 {
                                    continue;
                                }
                                let k = (hand.room_id, th);
                                let cand = (
                                    (raw_rec.preflop_flags & pf_flags::IS_HERO) == 0,
                                    hand.timestamp_utc,
                                    hand.hand_uid,
                                    raw_rec.seat_idx,
                                    raw_rec.starting_stack,
                                );
                                acc.entry(k)
                                    .and_modify(|cur| {
                                        if (cand.0, cand.1, cand.2, cand.3)
                                            < (cur.0, cur.1, cur.2, cur.3)
                                        {
                                            *cur = cand;
                                        }
                                    })
                                    .or_insert(cand);
                            }
                        })?;
                        if let Some(e) = loop_err {
                            return Err(e);
                        }
                        Ok((acc, blk_buf))
                    },
                )
                .map(|res| res.map(|(acc, _)| acc))
                .try_reduce(TourneyMap::new, |mut a, b| {
                    for (k, cand) in b {
                        a.entry(k)
                            .and_modify(|cur| {
                                if (cand.0, cand.1, cand.2, cand.3)
                                    < (cur.0, cur.1, cur.2, cur.3)
                                {
                                    *cur = cand;
                                }
                            })
                            .or_insert(cand);
                    }
                    Ok(a)
                })
        })?;
        let mut out = std::collections::HashMap::with_capacity(merged.len());
        for (k, (_, _, _, _, stack)) in merged {
            out.insert(k, stack);
        }
        Ok(StageBaseStacks::ByTourney(out))
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_report(
    subject_label: &str,
    eval_ms: f64,
    st: Box<ReportState>,
    stack_edges: Vec<f64>,
    pot_edges: Vec<f64>,
    sample_cap: usize,
    top_cap: usize,
    sections: &PotReportSections,
    hand_strength_street: HandStrengthStreet,
    mtt_entries: Option<MttEntriesSummary>,
) -> PotReportResult {
    let summary_acc = if st.summary_from_by_pos {
        let mut s = BucketAcc::new();
        for acc in st.by_pos.iter() {
            s.merge_ref(acc, sample_cap);
        }
        s
    } else {
        st.summary
    };
    let summary = summary_acc.into_row("total".to_string(), "Итого".to_string(), sample_cap);

    let by_position = if sections.by_position {
        let mut pos_accs: [Option<BucketAcc>; 12] = (*st.by_pos).map(Some);
        let mut rows = Vec::with_capacity(POS_ORDER.len() + 1);
        for pos in POS_ORDER {
            let acc = pos_accs[pos as usize].take().unwrap();
            if acc.hands > 0 {
                rows.push(acc.into_row(
                    pos.as_str().to_lowercase(),
                    pos.as_str().to_string(),
                    sample_cap,
                ));
            }
        }
        if let Some(unk) = pos_accs[Position::Unknown as usize].take() {
            if unk.hands > 0 {
                rows.push(unk.into_row(
                    Position::Unknown.as_str().to_lowercase(),
                    Position::Unknown.as_str().to_string(),
                    sample_cap,
                ));
            }
        }
        rows
    } else {
        Vec::new()
    };

    let by_stack = if sections.by_stack {
        let labels = edge_bucket_labels(&stack_edges, "bb");
        st.by_stack
            .into_iter()
            .take(st.n_stack_buckets)
            .zip(labels)
            .map(|(acc, (k, lbl))| acc.into_row(k, lbl, sample_cap))
            .collect()
    } else {
        Vec::new()
    };

    let by_pot_size = if sections.by_pot_size {
        let labels = edge_bucket_labels(&pot_edges, "bb");
        st.by_pot
            .into_iter()
            .take(st.n_pot_buckets)
            .zip(labels)
            .map(|(acc, (k, lbl))| acc.into_row(k, lbl, sample_cap))
            .collect()
    } else {
        Vec::new()
    };

    let by_pot_type = if sections.by_pot_type {
        st.by_pot_type
            .into_iter()
            .zip(POT_TYPE_ROWS)
            .map(|(acc, (k, lbl))| acc.into_row(k.to_string(), lbl.to_string(), sample_cap))
            .collect()
    } else {
        Vec::new()
    };

    let by_stas_filters = if sections.by_stas_filters {
        st.by_stas
            .into_iter()
            .zip(StasFilterTag::ALL)
            .map(|(acc, tag)| {
                acc.into_row(tag.key().to_string(), tag.label().to_string(), sample_cap)
            })
            .collect()
    } else {
        Vec::new()
    };

    let by_hand_strength = if sections.by_hand_strength {
        let mut rows = Vec::new();
        for (acc, &(key, label, _, _)) in st
            .by_hand_strength
            .into_iter()
            .zip(crate::distributions::H2N_STRENGTH_META.iter())
            .rev()
        {
            if acc.hands > 0 {
                rows.push(acc.into_row(key.to_string(), label.to_string(), sample_cap));
            }
        }
        if st.hand_strength_unknown.hands > 0 {
            let unk_label = match hand_strength_street {
                HandStrengthStreet::Last => "Префлоп / без карт",
                HandStrengthStreet::Flop => "Без флопа / без карт",
                HandStrengthStreet::Turn => "Без тёрна / без карт",
                HandStrengthStreet::River => "Без ривера / без карт",
            };
            rows.push(st.hand_strength_unknown.into_row(
                "no_strength_data".to_string(),
                unk_label.to_string(),
                sample_cap,
            ));
        }
        rows
    } else {
        Vec::new()
    };

    let by_br_stage = if sections.by_br_stage
        && st.by_br_stage[0..3].iter().any(|acc| acc.hands > 0)
    {
        let mut br_accs: Vec<Option<BucketAcc>> = st.by_br_stage.into_iter().map(Some).collect();
        let mut rows = Vec::new();
        const BR_META: &[(usize, &str, &str)] = &[
            (0, "rush", "Rush (5-max · без баунти)"),
            (1, "mystery_ft", "Mystery FT (9-max · баунти)"),
            (2, "flipout", "Flipout (2–4-max · авто-олл-ин)"),
            (3, "mystery_ft_9", "Mystery FT · 9 игр."),
            (4, "mystery_ft_8", "Mystery FT · 8 игр."),
            (5, "mystery_ft_7", "Mystery FT · 7 игр."),
            (6, "mystery_ft_6", "Mystery FT · 6 игр."),
            (7, "mystery_ft_5", "Mystery FT · 5 игр."),
            (8, "mystery_ft_4", "Mystery FT · 4 игр."),
            (9, "mystery_ft_3", "Mystery FT · 3 игр."),
            (10, "mystery_ft_2", "Mystery FT · 2 игр. (HU)"),
        ];
        for &(idx, key, label) in BR_META {
            let acc = br_accs[idx].take().unwrap();
            if acc.hands > 0 {
                rows.push(acc.into_row(key.to_string(), label.to_string(), sample_cap));
            }
        }
        rows
    } else {
        Vec::new()
    };

    let top_won = st.top_won.finish(top_cap, cmp_won);
    let top_lost = st.top_lost.finish(top_cap, cmp_lost);
    let largest_pots = st.largest_pots.finish(top_cap, cmp_largest_pot);
    let biggest_ev_diff = st.biggest_ev_diff.finish(top_cap, cmp_ev_diff);

    PotReportResult {
        subject_label: subject_label.to_string(),
        eval_ms: round1(eval_ms),
        scanned_hands: st.scanned,
        matched_hands: st.matched,
        stack_edges_bb: stack_edges,
        pot_edges_bb: pot_edges,
        summary,
        by_position,
        by_stack,
        by_pot_size,
        by_pot_type,
        by_stas_filters,
        by_hand_strength,
        by_br_stage,
        top_won,
        top_lost,
        largest_pots,
        biggest_ev_diff,
        mtt_entries,
    }
}

fn bucket_rows_to_table_block(
    id: &str,
    title: &str,
    rows: &[PotBucketRow],
    summary: &PotBucketRow,
    is_cash: bool,
) -> serde_json::Value {
    let mut json_rows: Vec<serde_json::Value> = rows
        .iter()
        .chain(std::iter::once(summary))
        .map(|r| {
            serde_json::json!({
                "label": r.label,
                "hands": r.hands,
                "net_money": r.net_money,
                "bb_100": r.bb_per_100,
                "ev_bb_100": r.ev_bb_per_100,
                "nsd_bb_100": r.nsd_bb_per_100,
                "mean_pot": r.mean_pot_bb,
                "mean_inv": r.mean_invested_bb,
                "win_pct": r.win_pct,
                "sample_hand_uids": r.sample_hand_uids,
            })
        })
        .collect();
    if rows.is_empty() {
        json_rows.clear();
    }
    let mut cols = vec![
        serde_json::json!({ "key": "label", "label": "Группа" }),
        serde_json::json!({ "key": "hands", "label": "Руки", "format": "int" }),
    ];
    if is_cash {
        cols.push(serde_json::json!({ "key": "net_money", "label": "Net $" }));
    }
    cols.extend([
        serde_json::json!({ "key": "bb_100", "label": "bb/100", "format": "signed" }),
        serde_json::json!({ "key": "ev_bb_100", "label": "EV bb/100", "format": "signed" }),
        serde_json::json!({ "key": "nsd_bb_100", "label": "Non-SD bb/100", "format": "signed" }),
        serde_json::json!({ "key": "mean_pot", "label": "Ср. банк", "format": "bb" }),
        serde_json::json!({ "key": "mean_inv", "label": "Ср. влож.", "format": "bb" }),
        serde_json::json!({ "key": "win_pct", "label": "Win %", "format": "pct" }),
    ]);
    serde_json::json!({
        "id": id,
        "type": "table",
        "title": title,
        "span": 12,
        "columns": cols,
        "rows": json_rows,
    })
}

fn top_hands_to_table_block(id: &str, title: &str, hands: &[PotTopHand]) -> serde_json::Value {
    let json_rows: Vec<serde_json::Value> = hands
        .iter()
        .map(|h| {
            serde_json::json!({
                "pos": h.position,
                "cards": if h.hole_cards.is_empty() { "--".to_string() } else { h.hole_cards.join(" ") },
                "board": if h.board.is_empty() { "--".to_string() } else { h.board.join(" ") },
                "pot_bb": h.pot_bb,
                "net_bb": h.net_bb,
                "ev_bb": h.ev_bb,
                "inv_bb": h.invested_bb,
                "stack_bb": h.stack_bb,
                "spot": h.pot_type,
                "sample_hand_uids": [h.hand_uid],
            })
        })
        .collect();
    serde_json::json!({
        "id": id,
        "type": "table",
        "title": title,
        "span": 12,
        "columns": [
            { "key": "pos", "label": "Поз." },
            { "key": "cards", "label": "Рука" },
            { "key": "board", "label": "Борд" },
            { "key": "pot_bb", "label": "Банк bb", "format": "bb" },
            { "key": "net_bb", "label": "Net bb", "format": "signed_bb" },
            { "key": "ev_bb", "label": "EV bb", "format": "signed_bb" },
            { "key": "inv_bb", "label": "Влож. bb", "format": "bb" },
            { "key": "stack_bb", "label": "Стек bb", "format": "bb" },
            { "key": "spot", "label": "Тип банка" },
        ],
        "rows": json_rows,
    })
}

/// Convert a computed [`PotReportResult`] into a native `ReportCanvas` (`kind: "dashboard"`) JSON
/// payload so saved/exported reports render natively in «Отчёты этой базы» with 1-click Replayer!
pub fn pot_report_to_dashboard_json(title: &str, res: &PotReportResult) -> serde_json::Value {
    let mut blocks: Vec<serde_json::Value> = Vec::new();
    let s = &res.summary;
    let is_cash = s.is_cash;

    if !res.by_position.is_empty() {
        blocks.push(bucket_rows_to_table_block(
            "by_position",
            "По позициям",
            &res.by_position,
            s,
            is_cash,
        ));
    }
    if !res.by_stack.is_empty() {
        blocks.push(bucket_rows_to_table_block(
            "by_stack",
            "По глубине стека (bb)",
            &res.by_stack,
            s,
            is_cash,
        ));
    }
    if !res.by_pot_size.is_empty() {
        blocks.push(bucket_rows_to_table_block(
            "by_pot_size",
            "По размеру банка (bb)",
            &res.by_pot_size,
            s,
            is_cash,
        ));
    }
    if !res.by_stas_filters.is_empty() {
        blocks.push(bucket_rows_to_table_block(
            "by_stas",
            "Быстрые фильтры (Spot Tags)",
            &res.by_stas_filters,
            s,
            is_cash,
        ));
    }
    if !res.by_pot_type.is_empty() {
        blocks.push(bucket_rows_to_table_block(
            "by_pot_type",
            "По типу банка (SRP / 3BP / MW / BvB)",
            &res.by_pot_type,
            s,
            is_cash,
        ));
    }
    if !res.by_hand_strength.is_empty() {
        blocks.push(bucket_rows_to_table_block(
            "by_hand_strength",
            "Сила руки",
            &res.by_hand_strength,
            s,
            is_cash,
        ));
    }
    if !res.by_br_stage.is_empty() {
        blocks.push(bucket_rows_to_table_block(
            "by_br_stage",
            "Стадии Battle Royale",
            &res.by_br_stage,
            s,
            is_cash,
        ));
    }
    if !res.top_won.is_empty() {
        blocks.push(top_hands_to_table_block(
            "top_won",
            "Крупнейшие выигранные банки",
            &res.top_won,
        ));
    }
    if !res.top_lost.is_empty() {
        blocks.push(top_hands_to_table_block(
            "top_lost",
            "Крупнейшие проигранные банки",
            &res.top_lost,
        ));
    }
    if !res.largest_pots.is_empty() {
        blocks.push(top_hands_to_table_block(
            "largest_pots",
            "Самые большие банки",
            &res.largest_pots,
        ));
    }

    serde_json::json!({
        "kind": "dashboard",
        "title": title,
        "subtitle": format!("{} · {} раздач ({:.0} мс)", res.subject_label, res.matched_hands, res.eval_ms),
        "blocks": blocks,
        "pot_report": res,
    })
}

// ============================================================================
// Full Uncapped Paginated Hands Query for Pots Report & Bucket Drilldowns
// ============================================================================

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PotHandsSort {
    #[default]
    WonDesc,
    #[serde(alias = "won_asc")]
    LostAsc,
    ChipsDesc,
    ChipsAsc,
    PotDesc,
    PotAsc,
    EvBbDesc,
    EvBbAsc,
    EvDiffDesc,
    EvDiffAsc,
    DateDesc,
    DateAsc,
    StackDesc,
    StackAsc,
    InvestedDesc,
    InvestedAsc,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PotBucketDrill {
    Position {
        position: String,
    },
    StackBucket {
        #[serde(default)]
        min_bb: Option<f64>,
        #[serde(default)]
        max_bb: Option<f64>,
    },
    PotBucket {
        #[serde(default)]
        min_bb: Option<f64>,
        #[serde(default)]
        max_bb: Option<f64>,
    },
    StasTag {
        tag: StasFilterTag,
    },
    PotTypeRow {
        key: String,
    },
    HandStrength {
        #[serde(default)]
        slot: Option<u8>,
        #[serde(default)]
        street: HandStrengthStreet,
    },
    BattleRoyaleStage {
        key: String,
    },
}

#[inline]
fn matches_br_stage_key(br_stage_u8: u8, n_players: u8, key: &str) -> bool {
    match key {
        "rush" => br_stage_u8 == 1,
        "flipout" => br_stage_u8 == 2,
        "mystery_ft" => br_stage_u8 == 3,
        _ => {
            if let Some(rest) = key.strip_prefix("mystery_ft_") {
                if let Ok(n) = rest.parse::<u8>() {
                    return br_stage_u8 == 3 && n_players == n;
                }
            }
            false
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PotHandsPageResult {
    pub eval_ms: f64,
    pub total_count: u64,
    pub offset: usize,
    pub limit: usize,
    pub has_more: bool,
    pub items: Vec<PotTopHand>,
}

fn matches_drill(a: &AnalyzedHand, drill: &PotBucketDrill) -> bool {
    match drill {
        PotBucketDrill::Position { position } => {
            Position::from_u8(a.hero_pos_u8)
                .as_str()
                .eq_ignore_ascii_case(position.trim())
        }
        PotBucketDrill::StackBucket { min_bb, max_bb } => {
            if let Some(lo) = *min_bb {
                if a.stack_bb < lo {
                    return false;
                }
            }
            if let Some(hi) = *max_bb {
                if a.stack_bb >= hi {
                    return false;
                }
            }
            true
        }
        PotBucketDrill::PotBucket { min_bb, max_bb } => {
            if let Some(lo) = *min_bb {
                if a.pot_bb < lo {
                    return false;
                }
            }
            if let Some(hi) = *max_bb {
                if a.pot_bb >= hi {
                    return false;
                }
            }
            true
        }
        PotBucketDrill::StasTag { tag } => (a.stas_mask & tag.bit()) != 0,
        PotBucketDrill::PotTypeRow { key } => match key.as_str() {
            "srp_hu" => a.saw_flop && a.pot_type == PotTypeFilter::Srp && a.players_on_flop < 3,
            "srp_mw" => a.saw_flop && a.pot_type == PotTypeFilter::Srp && a.players_on_flop >= 3,
            "three_bet_hu" => {
                a.saw_flop && a.pot_type == PotTypeFilter::ThreeBet && a.players_on_flop < 3
            }
            "three_bet_mw" => {
                a.saw_flop && a.pot_type == PotTypeFilter::ThreeBet && a.players_on_flop >= 3
            }
            "four_bet_plus" => a.saw_flop && a.pot_type == PotTypeFilter::FourBetPlus,
            "bvb" => a.is_bvb,
            "limped" => {
                a.saw_flop
                    && matches!(
                        a.pot_type,
                        PotTypeFilter::Limped | PotTypeFilter::Unopened
                    )
            }
            "multiway_all" => a.saw_flop && a.players_on_flop >= 3,
            "preflop_only" => !a.saw_flop,
            _ => true,
        },
        PotBucketDrill::HandStrength { slot, .. } => a.strength_slot == *slot,
        PotBucketDrill::BattleRoyaleStage { key } => {
            matches_br_stage_key(a.br_stage_u8, a.n_players, key)
        }
    }
}

#[inline]
fn sort_key_for_hand(a: &AnalyzedHand, ts: i64, sort: PotHandsSort) -> f64 {
    match sort {
        PotHandsSort::WonDesc => a.net_bb,
        PotHandsSort::LostAsc => -a.net_bb,
        PotHandsSort::ChipsDesc => a.net_units as f64,
        PotHandsSort::ChipsAsc => -(a.net_units as f64),
        PotHandsSort::PotDesc => a.pot_bb,
        PotHandsSort::PotAsc => -a.pot_bb,
        PotHandsSort::EvBbDesc => a.ev_bb,
        PotHandsSort::EvBbAsc => -a.ev_bb,
        PotHandsSort::EvDiffDesc => a.net_bb - a.ev_bb,
        PotHandsSort::EvDiffAsc => a.ev_bb - a.net_bb,
        PotHandsSort::DateDesc => ts as f64,
        PotHandsSort::DateAsc => -(ts as f64),
        PotHandsSort::StackDesc => a.stack_bb,
        PotHandsSort::StackAsc => -a.stack_bb,
        PotHandsSort::InvestedDesc => a.invested_bb,
        PotHandsSort::InvestedAsc => -a.invested_bb,
    }
}

#[derive(Clone, Copy)]
struct RankedHandRef {
    score: f64,
    hand_uid: u64,
    seg_idx: u32,
    rec: PlayerHandRec,
}

#[inline]
fn cmp_ranked_desc(a: &RankedHandRef, b: &RankedHandRef) -> Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| b.hand_uid.cmp(&a.hand_uid))
        .then_with(|| a.rec.player_id.cmp(&b.rec.player_id))
        .then_with(|| a.rec.seat_idx.cmp(&b.rec.seat_idx))
}

#[derive(Clone, Copy)]
enum RankTarget {
    PlayerRows(usize),
    UniqueHands(usize),
}

#[inline]
fn trim_ranked_keep(acc: &mut Vec<RankedHandRef>, target: RankTarget) {
    let limit = match target {
        RankTarget::PlayerRows(n) | RankTarget::UniqueHands(n) => n,
    };
    if acc.len() < limit.saturating_mul(4) {
        return;
    }
    if matches!(target, RankTarget::UniqueHands(_)) {
        // Several players may contribute the same hand at different scores.
        // Keep its best row before trimming, or duplicates can evict other UIDs.
        let mut best = std::collections::HashMap::with_capacity(acc.len());
        for i in 0..acc.len() {
            let row = acc[i];
            let next = best.len();
            let dst = *best.entry(row.hand_uid).or_insert(next);
            if dst == next || cmp_ranked_desc(&row, &acc[dst]) == Ordering::Less {
                acc[dst] = row;
            }
        }
        acc.truncate(best.len());
    }
    // Partial buffers are only appended to each other. Order the survivors once.
    let keep = limit.saturating_mul(2);
    if keep < acc.len() {
        acc.select_nth_unstable_by(keep, cmp_ranked_desc);
        acc.truncate(keep);
    }
}

#[inline]
fn matches_cached_drill(c: &CachedPotHand, drill: &PotBucketDrill) -> bool {
    match drill {
        PotBucketDrill::Position { position } => Position::from_u8(c.hero_pos_u8)
            .as_str()
            .eq_ignore_ascii_case(position.trim()),
        PotBucketDrill::StackBucket { min_bb, max_bb } => {
            if let Some(lo) = *min_bb {
                if c.stack_bb < lo {
                    return false;
                }
            }
            if let Some(hi) = *max_bb {
                if c.stack_bb >= hi {
                    return false;
                }
            }
            true
        }
        PotBucketDrill::PotBucket { min_bb, max_bb } => {
            if let Some(lo) = *min_bb {
                if c.pot_bb < lo {
                    return false;
                }
            }
            if let Some(hi) = *max_bb {
                if c.pot_bb >= hi {
                    return false;
                }
            }
            true
        }
        PotBucketDrill::StasTag { tag } => (c.stas_mask & tag.bit()) != 0,
        PotBucketDrill::PotTypeRow { key } => {
            let saw_flop = (c.flags & CACHE_FLAG_SAW_FLOP) != 0;
            let is_bvb = (c.flags & CACHE_FLAG_IS_BVB) != 0;
            let pt = pot_type_from_u8(c.pot_type_u8);
            match key.as_str() {
                "srp_hu" => saw_flop && pt == PotTypeFilter::Srp && c.players_on_flop < 3,
                "srp_mw" => saw_flop && pt == PotTypeFilter::Srp && c.players_on_flop >= 3,
                "three_bet_hu" => {
                    saw_flop && pt == PotTypeFilter::ThreeBet && c.players_on_flop < 3
                }
                "three_bet_mw" => {
                    saw_flop && pt == PotTypeFilter::ThreeBet && c.players_on_flop >= 3
                }
                "four_bet_plus" => saw_flop && pt == PotTypeFilter::FourBetPlus,
                "bvb" => is_bvb,
                "limped" => {
                    saw_flop && matches!(pt, PotTypeFilter::Limped | PotTypeFilter::Unopened)
                }
                "multiway_all" => saw_flop && c.players_on_flop >= 3,
                "preflop_only" => !saw_flop,
                _ => true,
            }
        }
        PotBucketDrill::HandStrength { slot, .. } => c.strength_slot == *slot,
        PotBucketDrill::BattleRoyaleStage { key } => {
            matches_br_stage_key(c.br_stage_u8, c.n_players, key)
        }
    }
}

#[inline]
fn sort_key_for_cached(c: &CachedPotHand, sort: PotHandsSort) -> f64 {
    match sort {
        PotHandsSort::WonDesc => c.net_bb,
        PotHandsSort::LostAsc => -c.net_bb,
        PotHandsSort::ChipsDesc => c.net_units as f64,
        PotHandsSort::ChipsAsc => -(c.net_units as f64),
        PotHandsSort::PotDesc => c.pot_bb,
        PotHandsSort::PotAsc => -c.pot_bb,
        PotHandsSort::EvBbDesc => c.ev_bb,
        PotHandsSort::EvBbAsc => -c.ev_bb,
        PotHandsSort::EvDiffDesc => c.net_bb - c.ev_bb,
        PotHandsSort::EvDiffAsc => c.ev_bb - c.net_bb,
        PotHandsSort::DateDesc => c.timestamp_utc as f64,
        PotHandsSort::DateAsc => -(c.timestamp_utc as f64),
        PotHandsSort::StackDesc => c.stack_bb,
        PotHandsSort::StackAsc => -c.stack_bb,
        PotHandsSort::InvestedDesc => c.invested_bb,
        PotHandsSort::InvestedAsc => -c.invested_bb,
    }
}

#[inline]
fn hydrate_cached_top_hand(c: &CachedPotHand, hand: &HandRec) -> PotTopHand {
    let hole_len = (c.hole_len as usize).min(c.hole_cards.len());
    let board_len = (hand.board_lens[0] as usize).min(5);
    let pt = pot_type_from_u8(c.pot_type_u8);
    let is_bvb = (c.flags & CACHE_FLAG_IS_BVB) != 0;
    let is_tourn = GameFormat::from_u8(hand.format).is_tournament();
    let bi_known = is_tourn && hand.buyin_is_known();
    PotTopHand {
        hand_uid: hand.hand_uid,
        player_id: c.player_id,
        seat_idx: c.seat_idx,
        timestamp_utc: c.timestamp_utc,
        position: Position::from_u8(c.hero_pos_u8).as_str().to_string(),
        hole_cards: format_card_bytes(&c.hole_cards[..hole_len]),
        board: format_card_bytes(&hand.boards[..board_len]),
        pot_bb: round2(c.pot_bb),
        net_bb: round2(c.net_bb),
        ev_bb: round2(c.ev_bb),
        postflop_net_bb: round2(c.postflop_net_bb),
        invested_bb: round2(c.invested_bb),
        stack_bb: round2(c.stack_bb),
        pot_type: if is_bvb && pt == PotTypeFilter::Srp {
            "BvB SRP".to_string()
        } else {
            pt.label().to_string()
        },
        players_on_flop: c.players_on_flop,
        allin_preflop: (c.flags & CACHE_FLAG_ALLIN_PF) != 0,
        went_to_sd: (c.flags & CACHE_FLAG_WENT_TO_SD) != 0,
        busted: (c.flags & CACHE_FLAG_BUSTED) != 0,
        bb_units: hand.bb_units,
        sb_units: hand.sb_units,
        ante_units: hand.ante_units,
        net_units: c.net_units,
        pot_units: c.pot_units,
        currency: if is_tourn {
            "chips".to_string()
        } else {
            currency_code_str(hand.currency).to_string()
        },
        buyin_cents: if bi_known { hand.buyin_cents } else { 0 },
        buyin_usd_cents: if bi_known { hand.buyin_usd_cents() } else { 0 },
        buyin_currency: if bi_known {
            currency_code_str(hand.buyin_currency).to_string()
        } else {
            String::new()
        },
        buyin_known: bi_known,
        room_id: hand.room_id,
        game_format: hand.format,
    }
}

fn collect_cached_pot_matches(
    index: &CachedPotHandIndex,
    drill: Option<&PotBucketDrill>,
    sort: PotHandsSort,
    only_with_hole_cards: bool,
) -> Vec<(f64, u32)> {
    let mut matched: Vec<(f64, u32)> = Vec::new();
    match drill {
        Some(d) => {
            for (i, c) in index.hands.iter().enumerate() {
                if only_with_hole_cards && c.hole_len < 2 {
                    continue;
                }
                if matches_cached_drill(c, d) {
                    matched.push((sort_key_for_cached(c, sort), i as u32));
                }
            }
        }
        None => {
            matched.reserve(index.hands.len());
            for (i, c) in index.hands.iter().enumerate() {
                if only_with_hole_cards && c.hole_len < 2 {
                    continue;
                }
                matched.push((sort_key_for_cached(c, sort), i as u32));
            }
        }
    }
    matched
}

fn cmp_cached_pot_match(
    index: &CachedPotHandIndex,
    &(sa, ia): &(f64, u32),
    &(sb, ib): &(f64, u32),
) -> std::cmp::Ordering {
    let a = &index.hands[ia as usize];
    let b = &index.hands[ib as usize];
    sb.total_cmp(&sa)
        .then_with(|| b.hand_uid.cmp(&a.hand_uid))
        .then_with(|| a.player_id.cmp(&b.player_id))
        .then_with(|| a.seat_idx.cmp(&b.seat_idx))
}

/// Partition off the requested ranks, ordering only the returned window.
/// The remaining suffix can be used for the next window without revisiting earlier ranks.
fn rank_cached_window(
    index: &CachedPotHandIndex,
    rows: &mut [(f64, u32)],
    offset: usize,
    end: usize,
) {
    let cmp = |a: &(f64, u32), b: &(f64, u32)| cmp_cached_pot_match(index, a, b);
    if end < rows.len() {
        rows.select_nth_unstable_by(end, cmp);
    }
    if offset > 0 {
        rows[..end].select_nth_unstable_by(offset, cmp);
    }
    rows[offset..end].sort_unstable_by(cmp);
}

/// Fast O(N) in-RAM query over [`CachedPotHandIndex`] for row drilldowns, sorting, and pagination.
/// Hydrates only the requested `[offset..offset+limit]` slice directly via mmap without
/// decompressing `events.zst` or `players.zst`!
pub fn query_cached_pot_hands(
    db: &Database,
    index: &CachedPotHandIndex,
    drill: Option<&PotBucketDrill>,
    sort: PotHandsSort,
    offset: usize,
    limit: usize,
) -> Result<PotHandsPageResult> {
    let t0 = Instant::now();
    let limit = limit.clamp(1, 500);

    let mut matched = collect_cached_pot_matches(index, drill, sort, false);

    let total_count = matched.len() as u64;
    let offset = offset.min(100_000).min(matched.len());
    let end = offset.saturating_add(limit).min(matched.len());
    let has_more = (end as u64) < total_count && end > offset;

    let mut items = Vec::with_capacity(end.saturating_sub(offset));
    if offset < end {
        rank_cached_window(index, &mut matched, offset, end);
        let segs = db.segments();
        for &(_, idx) in &matched[offset..end] {
            let c = &index.hands[idx as usize];
            let Some(seg) = segs.get(c.seg_idx as usize) else {
                continue;
            };
            let Some(hand) = seg.hands().get(c.hand_local_idx as usize) else {
                continue;
            };
            items.push(hydrate_cached_top_hand(c, hand));
        }
    }

    Ok(PotHandsPageResult {
        eval_ms: round1(t0.elapsed().as_secs_f64() * 1000.0),
        total_count,
        offset,
        limit,
        has_more,
        items,
    })
}

/// Fast in-RAM `hand_uid` extraction over [`CachedPotHandIndex`] (up to `50_000` unique hands)
/// for Vychitka / Spot Study selection without hydrating full hand rows.
pub fn query_cached_pot_hand_uids(
    index: &CachedPotHandIndex,
    drill: Option<&PotBucketDrill>,
    sort: PotHandsSort,
    limit: usize,
    only_with_hole_cards: bool,
) -> (Vec<u64>, u64) {
    let limit = limit.clamp(1, 50_000);
    let mut matched = collect_cached_pot_matches(index, drill, sort, only_with_hole_cards);
    let total_count = matched.len() as u64;
    let mut seen = HashSet::with_capacity(limit.min(matched.len()));
    let mut uids = Vec::with_capacity(limit.min(matched.len()));
    // Several players can contribute the same hand, even with different scores.
    // Expand into the lower-ranked suffix only when duplicates leave the result short.
    let mut remaining = matched.as_mut_slice();
    let mut batch = limit;
    while !remaining.is_empty() {
        let end = batch.min(remaining.len());
        rank_cached_window(index, remaining, 0, end);
        for &(_, idx) in &remaining[..end] {
            let uid = index.hands[idx as usize].hand_uid;
            if seen.insert(uid) {
                uids.push(uid);
                if uids.len() == limit {
                    return (uids, total_count);
                }
            }
        }
        remaining = &mut remaining[end..];
        batch = batch.saturating_mul(2);
    }
    (uids, total_count)
}

/// Paginated, completely uncapped hand query for any Pots Report filter + optional clicked row drilldown.
/// Supports stepping through EVERY matching hand (thousands or hundreds of thousands) via `offset` + `limit`!
pub fn query_pot_report_hands(
    db: &Database,
    subject: &Subject,
    spec: &PotReportSpec,
    drill: Option<&PotBucketDrill>,
    sort: PotHandsSort,
    offset: usize,
    limit: usize,
) -> Result<PotHandsPageResult> {
    query_pot_report_hands_cancellable(db, subject, spec, drill, sort, offset, limit, &|| false)
}

#[inline]
fn pot_ranking_needs_events(
    spec: &PotReportSpec,
    drill: Option<&PotBucketDrill>,
    sort: PotHandsSort,
    need_dec_stacks: bool,
    has_spot_rt: bool,
    has_stage_base: bool,
) -> bool {
    if need_dec_stacks || has_spot_rt || has_stage_base {
        return true;
    }
    if spec.saw_flop != TriFilter::Any
        || spec.allin_preflop != TriFilter::Any
        || spec.flop_players != FlopPlayersFilter::Any
        || !spec.pot_types.is_empty()
        || !spec.stas_tags.is_empty()
        || spec.min_pot_bb.is_some()
        || spec.max_pot_bb.is_some()
        || spec.min_invested_bb.is_some()
        || spec.max_invested_bb.is_some()
    {
        return true;
    }
    if spec.stack_basis == PotReportStackBasis::Effective
        && (spec.min_stack_bb.is_some() || spec.max_stack_bb.is_some())
    {
        return true;
    }
    if spec.net_scope == NetThresholdScope::Postflop
        && (spec.min_won_bb.is_some()
            || spec.min_lost_bb.is_some()
            || spec.min_abs_net_bb.is_some())
    {
        return true;
    }
    if let Some(d) = drill {
        let drill_needs_ev = match d {
            PotBucketDrill::Position { .. } | PotBucketDrill::BattleRoyaleStage { .. } => false,
            PotBucketDrill::StackBucket { .. } => spec.stack_basis != PotReportStackBasis::Own,
            PotBucketDrill::StasTag { tag } => *tag != StasFilterTag::Bust,
            PotBucketDrill::PotBucket { .. }
            | PotBucketDrill::PotTypeRow { .. }
            | PotBucketDrill::HandStrength { .. } => true,
        };
        if drill_needs_ev {
            return true;
        }
    }
    match sort {
        PotHandsSort::WonDesc
        | PotHandsSort::LostAsc
        | PotHandsSort::ChipsDesc
        | PotHandsSort::ChipsAsc
        | PotHandsSort::EvBbDesc
        | PotHandsSort::EvBbAsc
        | PotHandsSort::EvDiffDesc
        | PotHandsSort::EvDiffAsc
        | PotHandsSort::DateDesc
        | PotHandsSort::DateAsc => false,
        PotHandsSort::StackDesc | PotHandsSort::StackAsc => {
            spec.stack_basis != PotReportStackBasis::Own
        }
        PotHandsSort::PotDesc
        | PotHandsSort::PotAsc
        | PotHandsSort::InvestedDesc
        | PotHandsSort::InvestedAsc => true,
    }
}

/// Exact zero-event filter + sort key when `pot_ranking_needs_events(...) == false`.
/// Provably identical to `analyze_hand` + `passes_full_spec` + `matches_drill` + `sort_key_for_hand`.
#[inline]
fn rank_hand_without_events(
    hand: &HandRec,
    player: &PlayerHandRec,
    spec: &PotReportSpec,
    drill: Option<&PotBucketDrill>,
    sort: PotHandsSort,
) -> Option<f64> {
    let bb = (hand.bb_units.max(1)) as f64;
    let net_bb = player.net_units as f64 / bb;
    let ev_bb = player.ev_net_units as f64 / bb;
    let went_to_sd = (player.preflop_flags & pf_flags::WENT_TO_SD) != 0;
    let vpip = (player.preflop_flags & pf_flags::VPIP) != 0;
    let is_tourney = GameFormat::from_u8(hand.format).is_tournament();
    let busted = is_tourney && (player.starting_stack + player.net_units) <= 100;

    if !spec.went_to_sd.matches(went_to_sd) {
        return None;
    }
    if spec.vpip_only && !vpip {
        return None;
    }
    if spec.busted_only && !busted {
        return None;
    }
    let stack_bb = player.starting_stack.max(0) as f64 / bb;
    if let Some(lo) = spec.min_stack_bb {
        if stack_bb < lo {
            return None;
        }
    }
    if let Some(hi) = spec.max_stack_bb {
        if stack_bb > hi {
            return None;
        }
    }
    if let Some(min_w) = spec.min_won_bb {
        if net_bb < min_w {
            return None;
        }
    }
    if let Some(min_l) = spec.min_lost_bb {
        if net_bb > -min_l.abs() {
            return None;
        }
    }
    if let Some(min_abs) = spec.min_abs_net_bb {
        if net_bb.abs() < min_abs.abs() {
            return None;
        }
    }
    if let Some(d) = drill {
        let ok = match d {
            PotBucketDrill::Position { position } => {
                Position::from_u8(canonical_hero_position(hand, player))
                    .as_str()
                    .eq_ignore_ascii_case(position.trim())
            }
            PotBucketDrill::BattleRoyaleStage { key } => {
                let br_stage_u8 = hand.battle_royale_stage().map_or(0, |s| s as u8);
                matches_br_stage_key(br_stage_u8, hand.n_players, key)
            }
            PotBucketDrill::StackBucket { min_bb, max_bb } => {
                min_bb.is_none_or(|lo| stack_bb >= lo) && max_bb.is_none_or(|hi| stack_bb < hi)
            }
            PotBucketDrill::StasTag {
                tag: StasFilterTag::Bust,
            } => busted,
            _ => unreachable!("pot_ranking_needs_events must be true for this drill"),
        };
        if !ok {
            return None;
        }
    }
    let score = match sort {
        PotHandsSort::WonDesc => net_bb,
        PotHandsSort::LostAsc => -net_bb,
        PotHandsSort::ChipsDesc => player.net_units as f64,
        PotHandsSort::ChipsAsc => -(player.net_units as f64),
        PotHandsSort::EvBbDesc => ev_bb,
        PotHandsSort::EvBbAsc => -ev_bb,
        PotHandsSort::EvDiffDesc => net_bb - ev_bb,
        PotHandsSort::EvDiffAsc => ev_bb - net_bb,
        PotHandsSort::DateDesc => hand.timestamp_utc as f64,
        PotHandsSort::DateAsc => -(hand.timestamp_utc as f64),
        PotHandsSort::StackDesc => stack_bb,
        PotHandsSort::StackAsc => -stack_bb,
        _ => unreachable!("pot_ranking_needs_events must be true for this sort"),
    };
    Some(score)
}

#[allow(clippy::too_many_arguments)]
fn rank_pot_report_hands_cancellable<F>(
    db: &Database,
    subject: &Subject,
    spec: &PotReportSpec,
    drill: Option<&PotBucketDrill>,
    sort: PotHandsSort,
    keep_target: RankTarget,
    only_with_hole_cards: bool,
    is_cancelled: &F,
) -> Result<(Vec<RankedHandRef>, u64, bool)>
where
    F: Fn() -> bool + Sync,
{
    if is_cancelled() {
        return Err(crate::error::StatsError::Cancelled);
    }
    let cancel_flag = AtomicBool::new(false);
    let used_hot_seats = AtomicBool::new(false);
    let cancel: Option<&(dyn Fn() -> bool + Sync)> = Some(is_cancelled);
    let mut required_stas_mask = 0u8;
    for &t in &spec.stas_tags {
        required_stas_mask |= t.bit();
    }
    let drill_pos_filter: Option<&str> = match drill {
        Some(PotBucketDrill::Position { position }) => Some(position.trim()),
        _ => None,
    };

    let compiled_filter = spec.filter.compile(subject);
    let need_dec_stacks = !compiled_filter.decision_stack_filters.is_empty();
    let spot_rt = SpotStatRuntime::compile(
        spec.spot_stat_spec.as_ref(),
        spec.spot_stat_match.as_deref(),
        spec.filter.allin_mode,
    )?;
    let strength_street_opt = match drill {
        Some(PotBucketDrill::HandStrength { street, .. }) => Some(*street),
        _ => None,
    };
    if compiled_filter.impossible {
        return Ok((Vec::new(), 0, false));
    }

    let tombstoned = load_tombstoned_set(db)?;
    let has_tombstones = !tombstoned.is_empty();
    let has_overlays = db_has_live_overlays(db);
    let need_hole_cards = compiled_filter.only_with_hole_cards || only_with_hole_cards;
    // Never filter by `HAS_HOLE_CARDS` before `apply_card_overlay` when live overlays exist!
    let req_pf_flags: u64 = if spec.vpip_only { pf_flags::VPIP } else { 0 }
        | if spec.went_to_sd == TriFilter::Only {
            pf_flags::WENT_TO_SD
        } else {
            0
        }
        | if need_hole_cards && !has_overlays {
            pf_flags::HAS_HOLE_CARDS
        } else {
            0
        };
    let stage_base = if spec.min_stage_x.is_some() || spec.max_stage_x.is_some() {
        Some(collect_stage_base_stacks(
            db,
            subject,
            &spec.filter,
            &tombstoned,
            cancel,
        )?)
    } else {
        None
    };

    let allin_mode = spec.filter.allin_mode;
    let overlays = db.card_overlay_view();
    let ranking_needs_events = pot_ranking_needs_events(
        spec,
        drill,
        sort,
        need_dec_stacks,
        spot_rt.is_some(),
        stage_base.is_some(),
    );
    let can_use_pot_meta = ranking_needs_events && !need_dec_stacks && spot_rt.is_none();

    let explicit_list = subject.explicit_members();
    let large_matcher = explicit_list
        .as_ref()
        .filter(|ms| ms.len() > LARGE_EXPLICIT_MEMBER_THRESHOLD)
        .map(|ms| ExplicitMemberMatcher::from_members(ms));

    let segs = db.segments();
    let (mut ranked, exact_all_count): (Vec<RankedHandRef>, Option<u64>) = match explicit_list {
        Some(ref members) if members.is_empty() => (Vec::new(), None),
        Some(members) if members.len() <= LARGE_EXPLICIT_MEMBER_THRESHOLD => {
            let mut seg_groups = Vec::new();
            for (seg_idx, seg) in segs.iter().enumerate() {
                let hdr = seg.header();
                if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                    continue;
                }
                if hdr.n_hands == 0 || !compiled_filter.segment_may_match(hdr) {
                    continue;
                }
                if stage_base.is_some()
                    && (!seg.has_tournament_hashes()
                        || (hdr.format_mask != 0 && (hdr.format_mask & ALL_TOURNEY_FORMAT_MASK) == 0))
                {
                    continue;
                }
                let mut seg_members = Vec::new();
                for m in &members {
                    if let Some(lo) = m.min_timestamp_utc {
                        if hdr.max_timestamp_utc < lo {
                            continue;
                        }
                    }
                    if let Some(hi) = m.max_timestamp_utc {
                        if hdr.min_timestamp_utc > hi {
                            continue;
                        }
                    }
                    if seg.player_csr_entry(m.player_id).is_some() {
                        seg_members.push((m.player_id, m.min_timestamp_utc, m.max_timestamp_utc));
                    }
                }
                if !seg_members.is_empty() {
                    seg_groups.push((seg_idx as u32, seg, seg_members));
                }
            }

            let use_inner_par = seg_groups.len() <= 8;
            let eval_chunk = |seg_idx: u32,
                              seg: &pd_storage::SegmentReader,
                              hands: &[HandRec],
                              pot_meta: Option<&pot_meta_sidecar::PotMetaSegment>,
                              chunk: &[PlayerHandRec]|
             -> Result<(Vec<RankedHandRef>, u64)> {
                let mut acc = Vec::new();
                let mut cnt = 0u64;
                if !ranking_needs_events {
                    for (idx_c, raw_rec) in chunk.iter().enumerate() {
                        if (idx_c & 255) == 0 && pot_poll_cancel(&cancel_flag, cancel) {
                            return Err(crate::error::StatsError::Cancelled);
                        }
                        let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                            continue;
                        };
                        let mut rec = *raw_rec;
                        if has_overlays {
                            overlays.apply(&mut rec);
                        }
                        if need_hole_cards && rec.hole_len < 2 {
                            continue;
                        }
                        let Some(score) =
                            rank_hand_without_events(hand, &rec, spec, drill, sort)
                        else {
                            continue;
                        };
                        cnt += 1;
                        acc.push(RankedHandRef {
                            score,
                            hand_uid: hand.hand_uid,
                            seg_idx,
                            rec,
                        });
                        trim_ranked_keep(&mut acc, keep_target);
                    }
                    return Ok((acc, cnt));
                }

                let mut ev_cursor = EventSuperchunkCursor::new(seg);
                let last_b = chunk
                    .last()
                    .map_or(0, |r| seg.event_block_for_hand_idx(r.hand_local_idx));
                let mut spot_scratch: Option<crate::vm::HandScratch> = None;
                let total_c = chunk.len();
                for (idx_c, raw_rec) in chunk.iter().enumerate() {
                    if (idx_c & 63) == 0 && pot_poll_cancel(&cancel_flag, cancel) {
                        return Err(crate::error::StatsError::Cancelled);
                    }
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        continue;
                    };
                    let mut rec = *raw_rec;
                    if has_overlays {
                        overlays.apply(&mut rec);
                    }
                    if need_hole_cards && rec.hole_len < 2 {
                        continue;
                    }
                    if let Some(meta) = pot_meta {
                        if let Some(a) = analyze_seat_from_pot_meta(
                            hand,
                            &rec,
                            meta,
                            rec.hand_local_idx as usize,
                            spec.stack_basis,
                            strength_street_opt,
                        ) {
                            if !passes_full_spec(&a, spec, required_stas_mask)
                                || !passes_stage_x_filter(
                                    stage_base.as_ref(),
                                    seg,
                                    hand,
                                    &rec,
                                    &a,
                                    spec,
                                )
                            {
                                continue;
                            }
                            if let Some(d) = drill {
                                if !matches_drill(&a, d) {
                                    continue;
                                }
                            }
                            let score = sort_key_for_hand(&a, hand.timestamp_utc, sort);
                            cnt += 1;
                            acc.push(RankedHandRef {
                                score,
                                hand_uid: hand.hand_uid,
                                seg_idx,
                                rec,
                            });
                            trim_ranked_keep(&mut acc, keep_target);
                            continue;
                        }
                    }
                    let events = ev_cursor.read_for_hand(
                        hand,
                        rec.hand_local_idx,
                        total_c.saturating_sub(idx_c + 1),
                        last_b,
                        || pot_poll_cancel(&cancel_flag, cancel),
                    )?;
                    if need_dec_stacks
                        && !crate::vm::hand_matches_decision_stacks(
                            hand,
                            &rec,
                            events,
                            &compiled_filter,
                        )
                    {
                        continue;
                    }
                    let a = analyze_hand(
                        hand,
                        &rec,
                        events,
                        spec.stack_basis,
                        allin_mode,
                        strength_street_opt,
                    );
                    if !passes_full_spec(&a, spec, required_stas_mask)
                        || !passes_stage_x_filter(stage_base.as_ref(), seg, hand, &rec, &a, spec)
                        || !passes_spot_stat(
                            spot_rt.as_ref(),
                            &mut spot_scratch,
                            hand,
                            &rec,
                            events,
                        )
                    {
                        continue;
                    }
                    if let Some(d) = drill {
                        if !matches_drill(&a, d) {
                            continue;
                        }
                    }
                    let score = sort_key_for_hand(&a, hand.timestamp_utc, sort);
                    cnt += 1;
                    acc.push(RankedHandRef {
                        score,
                        hand_uid: hand.hand_uid,
                        seg_idx,
                        rec,
                    });
                    trim_ranked_keep(&mut acc, keep_target);
                }
                Ok((acc, cnt))
            };

            stats_pool().install(|| {
                seg_groups
                    .into_par_iter()
                    .try_fold(
                        || (Vec::<RankedHandRef>::new(), 0u64),
                        |(mut acc, mut cnt), (seg_idx, seg, seg_members)| -> Result<_> {
                            if pot_poll_cancel(&cancel_flag, cancel) {
                                return Err(crate::error::StatsError::Cancelled);
                            }
                            let hands = seg.hands();
                            let mut recs = seg.read_multi_player_hands_ephemeral_cancellable(
                                &seg_members,
                                req_pf_flags,
                                false,
                                Some(&cancel_flag),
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
                                    if has_overlays {
                                        if !compiled_filter.matches_hand_non_card(hand, raw_rec) {
                                            return false;
                                        }
                                    } else if !compiled_filter.matches_hand(hand, raw_rec) {
                                        return false;
                                    }
                                    if let Some(pos_str) = drill_pos_filter {
                                        if !Position::from_u8(canonical_hero_position(
                                            hand, raw_rec,
                                        ))
                                        .as_str()
                                        .eq_ignore_ascii_case(pos_str)
                                        {
                                            return false;
                                        }
                                    }
                                    passes_cheap_prefilter(hand, raw_rec, spec)
                                },
                            )?;
                            if recs.is_empty() {
                                return Ok((acc, cnt));
                            }
                            if seg_members.len() > 1 {
                                recs.sort_unstable_by_key(|r| {
                                    (r.hand_local_idx, r.player_id, r.seat_idx)
                                });
                                recs.dedup_by_key(|r| {
                                    (r.hand_local_idx, r.player_id, r.seat_idx)
                                });
                            }
                            let pot_meta = if can_use_pot_meta {
                                pot_meta_sidecar::load_pot_meta(seg)
                            } else {
                                None
                            };
                            if use_inner_par && recs.len() >= 4_096 {
                                if seg_members.len() == 1 && ranking_needs_events && pot_meta.is_none() {
                                    recs.sort_unstable_by_key(|r| {
                                        (r.hand_local_idx, r.player_id, r.seat_idx)
                                    });
                                }
                                let (mut seg_acc, seg_cnt) = recs
                                    .par_chunks(2_048)
                                    .map(|chunk| {
                                        eval_chunk(seg_idx, seg, hands, pot_meta.as_ref(), chunk)
                                    })
                                    .try_reduce(
                                        || (Vec::new(), 0u64),
                                        |(mut a, ca), (mut b, cb)| {
                                            a.append(&mut b);
                                            trim_ranked_keep(&mut a, keep_target);
                                            Ok((a, ca + cb))
                                        },
                                    )?;
                                acc.append(&mut seg_acc);
                                trim_ranked_keep(&mut acc, keep_target);
                                cnt += seg_cnt;
                            } else {
                                let (mut seg_acc, seg_cnt) =
                                    eval_chunk(seg_idx, seg, hands, pot_meta.as_ref(), &recs)?;
                                acc.append(&mut seg_acc);
                                trim_ranked_keep(&mut acc, keep_target);
                                cnt += seg_cnt;
                            }
                            Ok((acc, cnt))
                        },
                    )
                    .try_reduce(
                        || (Vec::new(), 0u64),
                        |(mut a, ca), (mut b, cb)| {
                            a.append(&mut b);
                            trim_ranked_keep(&mut a, keep_target);
                            Ok((a, ca + cb))
                        },
                    )
                    .map(|(v, total)| (v, Some(total)))
            })?
        }
        _ => {
            // AllPlayers / RoomFilter / large Cohort/Alias (> 2_048 members):
            // 1. Zero-event fast path when ranking doesn't depend on events.
            // 2. Zero-event `pot_meta.bin` fast path when present.
            // 3. Superchunk event-block-ordered single-pass `analyze_hand_shared` via `hand_players_index()`.
            // 4. Fallback: bulk player blocks + `EventSuperchunkCursor`.
            let matching_segs: Vec<(u32, _)> = segs
                .iter()
                .enumerate()
                .filter(|(_, seg)| {
                    let hdr = seg.header();
                    if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                        return false;
                    }
                    hdr.n_hands > 0
                        && compiled_filter.segment_may_match(hdr)
                        && (stage_base.is_none()
                            || (seg.has_tournament_hashes()
                                && (hdr.format_mask == 0
                                    || (hdr.format_mask & ALL_TOURNEY_FORMAT_MASK) != 0)))
                })
                .map(|(i, s)| (i as u32, s))
                .collect();
            stats_pool().install(|| {
                matching_segs
                    .into_par_iter()
                    .try_fold(
                        || {
                            (
                                Vec::<RankedHandRef>::new(),
                                0u64,
                                Vec::<PlayerHandRec>::with_capacity(4096),
                                Vec::<u8>::new(),
                                Vec::<PlayerHandRec>::new(),
                                Vec::<EventV2Rec>::new(),
                                Vec::<u8>::new(),
                                None::<crate::vm::HandScratch>,
                            )
                        },
                        |(
                            mut acc,
                            mut cnt,
                            mut blk_buf,
                            mut ph_raw_buf,
                            mut pending,
                            mut ev_buf,
                            mut ev_comp_buf,
                            mut spot_scratch,
                        ),
                         (seg_idx, seg)|
                         -> Result<_> {
                            if pot_poll_cancel(&cancel_flag, cancel) {
                                return Err(crate::error::StatsError::Cancelled);
                            }
                            let hands = seg.hands();
                            let is_v2 = seg.is_v2();

                            // Path 0: Zero-event ranking fast path (zero-Zstd `hand_seats_hot` when available,
                            // falling back to 64-block bulk player stream; ZERO events!).
                            if !ranking_needs_events {
                                if !has_overlays && strength_street_opt.is_none() {
                                    if let Some(hot) = seg.hand_seats_hot() {
                                        used_hot_seats.store(true, AtomicOrdering::Relaxed);
                                        let upload_ids_col = hot.upload_ids_col();
                                        let player_ids = hot.player_ids();
                                        let preflop_flags = hot.preflop_flags();
                                        for (h_idx, hand) in hands.iter().enumerate() {
                                            if (h_idx & 255) == 0
                                                && pot_poll_cancel(&cancel_flag, cancel)
                                            {
                                                return Err(crate::error::StatsError::Cancelled);
                                            }
                                            if has_tombstones
                                                && tombstoned.contains(&hand.upload_id)
                                            {
                                                continue;
                                            }
                                            if !compiled_filter.matches_hand_header(hand) {
                                                continue;
                                            }
                                            for slot in hot.hand_seat_range(h_idx) {
                                                let pid = player_ids[slot];
                                                if let Some(ref m) = large_matcher {
                                                    if !m.matches(pid, hand.timestamp_utc) {
                                                        continue;
                                                    }
                                                }
                                                if req_pf_flags != 0
                                                    && (preflop_flags[slot] & req_pf_flags)
                                                        != req_pf_flags
                                                {
                                                    continue;
                                                }
                                                if has_tombstones
                                                    && upload_ids_col.is_some_and(|c| {
                                                        tombstoned.contains(&c[slot])
                                                    })
                                                {
                                                    continue;
                                                }
                                                let rec = hot.reconstruct_player_hand_rec(
                                                    h_idx as u32,
                                                    slot,
                                                    hand,
                                                );
                                                if !compiled_filter
                                                    .matches_hand_non_card(hand, &rec)
                                                {
                                                    continue;
                                                }
                                                if need_hole_cards && rec.hole_len < 2 {
                                                    continue;
                                                }
                                                if let Some(pos_str) = drill_pos_filter {
                                                    if !Position::from_u8(canonical_hero_position(
                                                        hand, &rec,
                                                    ))
                                                    .as_str()
                                                    .eq_ignore_ascii_case(pos_str)
                                                    {
                                                        continue;
                                                    }
                                                }
                                                if !passes_cheap_prefilter(hand, &rec, spec) {
                                                    continue;
                                                }
                                                let Some(score) = rank_hand_without_events(
                                                    hand, &rec, spec, drill, sort,
                                                ) else {
                                                    continue;
                                                };
                                                cnt += 1;
                                                acc.push(RankedHandRef {
                                                    score,
                                                    hand_uid: hand.hand_uid,
                                                    seg_idx,
                                                    rec,
                                                });
                                                trim_ranked_keep(&mut acc, keep_target);
                                            }
                                        }
                                        return Ok((
                                            acc,
                                            cnt,
                                            blk_buf,
                                            ph_raw_buf,
                                            pending,
                                            ev_buf,
                                            ev_comp_buf,
                                            spot_scratch,
                                        ));
                                    }
                                }
                                let mut stream_err: Option<crate::error::StatsError> = None;
                                seg.for_each_player_block_bulk_cancellable(
                                    Some(&cancel_flag),
                                    &mut blk_buf,
                                    &mut ph_raw_buf,
                                    |blk| {
                                        if stream_err.is_some() {
                                            return;
                                        }
                                        if pot_poll_cancel(&cancel_flag, cancel) {
                                            stream_err = Some(crate::error::StatsError::Cancelled);
                                            return;
                                        }
                                        for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                            if (idx_b & 255) == 0
                                                && pot_poll_cancel(&cancel_flag, cancel)
                                            {
                                                stream_err =
                                                    Some(crate::error::StatsError::Cancelled);
                                                return;
                                            }
                                            if has_tombstones
                                                && tombstoned.contains(&raw_rec.upload_id)
                                            {
                                                continue;
                                            }
                                            if let Some(ref m) = large_matcher {
                                                if !m.contains_player(raw_rec.player_id) {
                                                    continue;
                                                }
                                            }
                                            if req_pf_flags != 0
                                                && (raw_rec.preflop_flags & req_pf_flags)
                                                    != req_pf_flags
                                            {
                                                continue;
                                            }
                                            let Some(hand) =
                                                hands.get(raw_rec.hand_local_idx as usize)
                                            else {
                                                continue;
                                            };
                                            if has_tombstones
                                                && tombstoned.contains(&hand.upload_id)
                                            {
                                                continue;
                                            }
                                            if let Some(ref m) = large_matcher {
                                                if !m.matches(raw_rec.player_id, hand.timestamp_utc)
                                                {
                                                    continue;
                                                }
                                            }
                                            if !compiled_filter
                                                .matches_hand_non_card(hand, &raw_rec)
                                            {
                                                continue;
                                            }
                                            let mut rec = raw_rec;
                                            if has_overlays {
                                                overlays.apply(&mut rec);
                                            }
                                            if need_hole_cards && rec.hole_len < 2 {
                                                continue;
                                            }
                                            if let Some(pos_str) = drill_pos_filter {
                                                if !Position::from_u8(canonical_hero_position(
                                                    hand, &rec,
                                                ))
                                                .as_str()
                                                .eq_ignore_ascii_case(pos_str)
                                                {
                                                    continue;
                                                }
                                            }
                                            if !passes_cheap_prefilter(hand, &rec, spec) {
                                                continue;
                                            }
                                            let Some(score) = rank_hand_without_events(
                                                hand, &rec, spec, drill, sort,
                                            ) else {
                                                continue;
                                            };
                                            cnt += 1;
                                            acc.push(RankedHandRef {
                                                score,
                                                hand_uid: hand.hand_uid,
                                                seg_idx,
                                                rec,
                                            });
                                            trim_ranked_keep(&mut acc, keep_target);
                                        }
                                    },
                                )?;
                                if let Some(e) = stream_err {
                                    return Err(e);
                                }
                                return Ok((
                                    acc,
                                    cnt,
                                    blk_buf,
                                    ph_raw_buf,
                                    pending,
                                    ev_buf,
                                    ev_comp_buf,
                                    spot_scratch,
                                ));
                            }

                            // Path 1: Zero-event `pot_meta.bin` sidecar path (uses zero-Zstd `hand_seats_hot`
                            // when `!has_overlays && strength_street_opt.is_none()`!).
                            if can_use_pot_meta {
                                if let Some(meta) = pot_meta_sidecar::load_pot_meta(seg) {
                                    let mut ev_cursor = EventSuperchunkCursor::new(seg);
                                    if !has_overlays && strength_street_opt.is_none() {
                                        if let Some(hot) = seg.hand_seats_hot() {
                                            used_hot_seats.store(true, AtomicOrdering::Relaxed);
                                            let upload_ids_col = hot.upload_ids_col();
                                            let player_ids = hot.player_ids();
                                            let preflop_flags = hot.preflop_flags();
                                            for (h_idx, hand) in hands.iter().enumerate() {
                                                if (h_idx & 255) == 0
                                                    && pot_poll_cancel(&cancel_flag, cancel)
                                                {
                                                    return Err(crate::error::StatsError::Cancelled);
                                                }
                                                if has_tombstones
                                                    && tombstoned.contains(&hand.upload_id)
                                                {
                                                    continue;
                                                }
                                                if !compiled_filter.matches_hand_header(hand) {
                                                    continue;
                                                }
                                                for slot in hot.hand_seat_range(h_idx) {
                                                    let pid = player_ids[slot];
                                                    if let Some(ref m) = large_matcher {
                                                        if !m.matches(pid, hand.timestamp_utc) {
                                                            continue;
                                                        }
                                                    }
                                                    if req_pf_flags != 0
                                                        && (preflop_flags[slot] & req_pf_flags)
                                                            != req_pf_flags
                                                    {
                                                        continue;
                                                    }
                                                    if has_tombstones
                                                        && upload_ids_col.is_some_and(|c| {
                                                            tombstoned.contains(&c[slot])
                                                        })
                                                    {
                                                        continue;
                                                    }
                                                    let rec = hot.reconstruct_player_hand_rec(
                                                        h_idx as u32,
                                                        slot,
                                                        hand,
                                                    );
                                                    if !compiled_filter
                                                        .matches_hand_non_card(hand, &rec)
                                                    {
                                                        continue;
                                                    }
                                                    if need_hole_cards && rec.hole_len < 2 {
                                                        continue;
                                                    }
                                                    if let Some(pos_str) = drill_pos_filter {
                                                        if !Position::from_u8(
                                                            canonical_hero_position(hand, &rec),
                                                        )
                                                        .as_str()
                                                        .eq_ignore_ascii_case(pos_str)
                                                        {
                                                            continue;
                                                        }
                                                    }
                                                    if !passes_cheap_prefilter(hand, &rec, spec) {
                                                        continue;
                                                    }
                                                    let a = if let Some(a_fast) =
                                                        analyze_seat_from_pot_meta(
                                                            hand,
                                                            &rec,
                                                            &meta,
                                                            h_idx,
                                                            spec.stack_basis,
                                                            None,
                                                        )
                                                    {
                                                        a_fast
                                                    } else {
                                                        let events = ev_cursor.read_for_hand(
                                                            hand,
                                                            rec.hand_local_idx,
                                                            0,
                                                            0,
                                                            || pot_poll_cancel(&cancel_flag, cancel),
                                                        )?;
                                                        analyze_hand(
                                                            hand,
                                                            &rec,
                                                            events,
                                                            spec.stack_basis,
                                                            allin_mode,
                                                            None,
                                                        )
                                                    };
                                                    if !passes_full_spec(
                                                        &a,
                                                        spec,
                                                        required_stas_mask,
                                                    ) || !passes_stage_x_filter(
                                                        stage_base.as_ref(),
                                                        seg,
                                                        hand,
                                                        &rec,
                                                        &a,
                                                        spec,
                                                    ) {
                                                        continue;
                                                    }
                                                    if let Some(d) = drill {
                                                        if !matches_drill(&a, d) {
                                                            continue;
                                                        }
                                                    }
                                                    let score = sort_key_for_hand(
                                                        &a,
                                                        hand.timestamp_utc,
                                                        sort,
                                                    );
                                                    cnt += 1;
                                                    acc.push(RankedHandRef {
                                                        score,
                                                        hand_uid: hand.hand_uid,
                                                        seg_idx,
                                                        rec,
                                                    });
                                                    trim_ranked_keep(&mut acc, keep_target);
                                                }
                                            }
                                            return Ok((
                                                acc,
                                                cnt,
                                                blk_buf,
                                                ph_raw_buf,
                                                pending,
                                                ev_buf,
                                                ev_comp_buf,
                                                spot_scratch,
                                            ));
                                        }
                                    }
                                    let mut stream_err: Option<crate::error::StatsError> = None;
                                    seg.for_each_player_block_bulk_cancellable(
                                        Some(&cancel_flag),
                                        &mut blk_buf,
                                        &mut ph_raw_buf,
                                        |blk| {
                                            if stream_err.is_some() {
                                                return;
                                            }
                                            if pot_poll_cancel(&cancel_flag, cancel) {
                                                stream_err =
                                                    Some(crate::error::StatsError::Cancelled);
                                                return;
                                            }
                                            for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                                if (idx_b & 63) == 0
                                                    && pot_poll_cancel(&cancel_flag, cancel)
                                                {
                                                    stream_err =
                                                        Some(crate::error::StatsError::Cancelled);
                                                    return;
                                                }
                                                if has_tombstones
                                                    && tombstoned.contains(&raw_rec.upload_id)
                                                {
                                                    continue;
                                                }
                                                if let Some(ref m) = large_matcher {
                                                    if !m.contains_player(raw_rec.player_id) {
                                                        continue;
                                                    }
                                                }
                                                if req_pf_flags != 0
                                                    && (raw_rec.preflop_flags & req_pf_flags)
                                                        != req_pf_flags
                                                {
                                                    continue;
                                                }
                                                let h_idx = raw_rec.hand_local_idx as usize;
                                                let Some(hand) = hands.get(h_idx) else {
                                                    continue;
                                                };
                                                if has_tombstones
                                                    && tombstoned.contains(&hand.upload_id)
                                                {
                                                    continue;
                                                }
                                                if let Some(ref m) = large_matcher {
                                                    if !m.matches(
                                                        raw_rec.player_id,
                                                        hand.timestamp_utc,
                                                    ) {
                                                        continue;
                                                    }
                                                }
                                                if !compiled_filter
                                                    .matches_hand_non_card(hand, &raw_rec)
                                                {
                                                    continue;
                                                }
                                                let mut rec = raw_rec;
                                                if has_overlays {
                                                    overlays.apply(&mut rec);
                                                }
                                                if need_hole_cards && rec.hole_len < 2 {
                                                    continue;
                                                }
                                                if let Some(pos_str) = drill_pos_filter {
                                                    if !Position::from_u8(canonical_hero_position(
                                                        hand, &rec,
                                                    ))
                                                    .as_str()
                                                    .eq_ignore_ascii_case(pos_str)
                                                    {
                                                        continue;
                                                    }
                                                }
                                                if !passes_cheap_prefilter(hand, &rec, spec) {
                                                    continue;
                                                }
                                                let a = if let Some(a_fast) =
                                                    analyze_seat_from_pot_meta(
                                                        hand,
                                                        &rec,
                                                        &meta,
                                                        h_idx,
                                                        spec.stack_basis,
                                                        strength_street_opt,
                                                    )
                                                {
                                                    a_fast
                                                } else {
                                                    let events = match ev_cursor.read_for_hand(
                                                        hand,
                                                        rec.hand_local_idx,
                                                        0,
                                                        0,
                                                        || pot_poll_cancel(&cancel_flag, cancel),
                                                    ) {
                                                        Ok(ev) => ev,
                                                        Err(e) => {
                                                            stream_err = Some(e);
                                                            return;
                                                        }
                                                    };
                                                    analyze_hand(
                                                        hand,
                                                        &rec,
                                                        events,
                                                        spec.stack_basis,
                                                        allin_mode,
                                                        strength_street_opt,
                                                    )
                                                };
                                                if !passes_full_spec(&a, spec, required_stas_mask)
                                                    || !passes_stage_x_filter(
                                                        stage_base.as_ref(),
                                                        seg,
                                                        hand,
                                                        &rec,
                                                        &a,
                                                        spec,
                                                    )
                                                {
                                                    continue;
                                                }
                                                if let Some(d) = drill {
                                                    if !matches_drill(&a, d) {
                                                        continue;
                                                    }
                                                }
                                                let score =
                                                    sort_key_for_hand(&a, hand.timestamp_utc, sort);
                                                cnt += 1;
                                                acc.push(RankedHandRef {
                                                    score,
                                                    hand_uid: hand.hand_uid,
                                                    seg_idx,
                                                    rec,
                                                });
                                                trim_ranked_keep(&mut acc, keep_target);
                                            }
                                        },
                                    )?;
                                    if let Some(e) = stream_err {
                                        return Err(e);
                                    }
                                    return Ok((
                                        acc,
                                        cnt,
                                        blk_buf,
                                        ph_raw_buf,
                                        pending,
                                        ev_buf,
                                        ev_comp_buf,
                                        spot_scratch,
                                    ));
                                }
                            }

                            // Path 2: Superchunk event-block-ordered single-pass `analyze_hand_shared` via `hand_players_index()`.
                            if let Some((hp_offsets, hp_positions)) = seg.hand_players_index() {
                                if seg.header().n_player_hands <= 1_000_000 {
                                    let players_len = read_all_player_hands_bulk_into(
                                        seg,
                                        Some(&cancel_flag),
                                        &mut blk_buf,
                                        &mut ph_raw_buf,
                                        &mut pending,
                                    )?;
                                    let players_buf = &pending[..players_len];
                                    let n_blocks = seg.event_block_count();
                                    let mut seat_recs: Vec<PlayerHandRec> = Vec::with_capacity(16);
                                    let mut blk_idx = 0usize;
                                    while blk_idx < n_blocks {
                                        if pot_poll_cancel(&cancel_flag, cancel) {
                                            return Err(crate::error::StatsError::Cancelled);
                                        }
                                        let super_opt = if is_v2 {
                                            seg.read_event_superchunk_raw(
                                                blk_idx,
                                                POOL_EVENT_SUPERCHUNK_BLOCKS,
                                                &mut ev_comp_buf,
                                            )?
                                        } else {
                                            None
                                        };
                                        let (end_blk, base_file_off, comp_len) = match super_opt {
                                            Some((eb, boff, clen)) if eb > blk_idx => {
                                                (eb, boff, clen)
                                            }
                                            _ => ((blk_idx + 1).min(n_blocks), 0, 0),
                                        };
                                        let comp_slice = &ev_comp_buf[..comp_len];
                                        for cur_b in blk_idx..end_blk {
                                            if pot_poll_cancel(&cancel_flag, cancel) {
                                                return Err(crate::error::StatsError::Cancelled);
                                            }
                                            let Some((h_start, h_end)) =
                                                seg.event_block_hand_range(cur_b)
                                            else {
                                                continue;
                                            };
                                            let mut blk_loaded = false;
                                            let mut base_ev_off = 0u64;
                                            let mut ev_len = 0usize;
                                            for h_idx in h_start..h_end {
                                                if ((h_idx - h_start) & 63) == 0
                                                    && pot_poll_cancel(&cancel_flag, cancel)
                                                {
                                                    return Err(crate::error::StatsError::Cancelled);
                                                }
                                                let hand = &hands[h_idx];
                                                if has_tombstones
                                                    && tombstoned.contains(&hand.upload_id)
                                                {
                                                    continue;
                                                }
                                                seat_recs.clear();
                                                let p_start = hp_offsets[h_idx] as usize;
                                                let p_end = hp_offsets[h_idx + 1] as usize;
                                                for &pos in
                                                    hp_positions.get(p_start..p_end).unwrap_or(&[])
                                                {
                                                    let Some(&raw_rec) =
                                                        players_buf.get(pos as usize)
                                                    else {
                                                        continue;
                                                    };
                                                    if has_tombstones
                                                        && tombstoned.contains(&raw_rec.upload_id)
                                                    {
                                                        continue;
                                                    }
                                                    if let Some(ref m) = large_matcher {
                                                        if !m.matches(
                                                            raw_rec.player_id,
                                                            hand.timestamp_utc,
                                                        ) {
                                                            continue;
                                                        }
                                                    }
                                                    if req_pf_flags != 0
                                                        && (raw_rec.preflop_flags & req_pf_flags)
                                                            != req_pf_flags
                                                    {
                                                        continue;
                                                    }
                                                    if !compiled_filter
                                                        .matches_hand_non_card(hand, &raw_rec)
                                                    {
                                                        continue;
                                                    }
                                                    let mut rec = raw_rec;
                                                    if has_overlays {
                                                        overlays.apply(&mut rec);
                                                    }
                                                    if need_hole_cards && rec.hole_len < 2 {
                                                        continue;
                                                    }
                                                    if let Some(pos_str) = drill_pos_filter {
                                                        if !Position::from_u8(
                                                            canonical_hero_position(hand, &rec),
                                                        )
                                                        .as_str()
                                                        .eq_ignore_ascii_case(pos_str)
                                                        {
                                                            continue;
                                                        }
                                                    }
                                                    if !passes_cheap_prefilter(hand, &rec, spec) {
                                                        continue;
                                                    }
                                                    seat_recs.push(rec);
                                                }
                                                if seat_recs.is_empty() {
                                                    continue;
                                                }
                                                let events: &[EventV2Rec] = if hand.event_count == 0
                                                {
                                                    &[]
                                                } else if !is_v2 {
                                                    seg.hand_events(hand)
                                                } else {
                                                    if !blk_loaded {
                                                        let loaded = if comp_len > 0 {
                                                            seg.decompress_event_block_from_superchunk(
                                                                cur_b,
                                                                base_file_off,
                                                                comp_slice,
                                                                &mut ev_buf,
                                                            )?
                                                        } else {
                                                            seg.read_event_block_into(
                                                                cur_b,
                                                                &mut ev_buf,
                                                            )?
                                                        };
                                                        if let Some((_, _, boff, len)) = loaded {
                                                            base_ev_off = boff;
                                                            ev_len = len;
                                                        }
                                                        blk_loaded = true;
                                                    }
                                                    let rs = hand
                                                        .event_offset
                                                        .saturating_sub(base_ev_off)
                                                        as usize;
                                                    let re =
                                                        rs.saturating_add(hand.event_count as usize);
                                                    ev_buf[..ev_len].get(rs..re).unwrap_or(&[])
                                                };
                                                let shared = analyze_hand_shared(hand, events);
                                                for rec in seat_recs.drain(..) {
                                                    if need_dec_stacks
                                                        && !crate::vm::hand_matches_decision_stacks(
                                                            hand,
                                                            &rec,
                                                            events,
                                                            &compiled_filter,
                                                        )
                                                    {
                                                        continue;
                                                    }
                                                    let a = analyze_seat_from_shared(
                                                        hand,
                                                        &rec,
                                                        &shared,
                                                        events,
                                                        spec.stack_basis,
                                                        allin_mode,
                                                        strength_street_opt,
                                                    );
                                                    if !passes_full_spec(
                                                        &a,
                                                        spec,
                                                        required_stas_mask,
                                                    ) || !passes_stage_x_filter(
                                                        stage_base.as_ref(),
                                                        seg,
                                                        hand,
                                                        &rec,
                                                        &a,
                                                        spec,
                                                    ) || !passes_spot_stat(
                                                        spot_rt.as_ref(),
                                                        &mut spot_scratch,
                                                        hand,
                                                        &rec,
                                                        events,
                                                    ) {
                                                        continue;
                                                    }
                                                    if let Some(d) = drill {
                                                        if !matches_drill(&a, d) {
                                                            continue;
                                                        }
                                                    }
                                                    let score = sort_key_for_hand(
                                                        &a,
                                                        hand.timestamp_utc,
                                                        sort,
                                                    );
                                                    cnt += 1;
                                                    acc.push(RankedHandRef {
                                                        score,
                                                        hand_uid: hand.hand_uid,
                                                        seg_idx,
                                                        rec,
                                                    });
                                                    trim_ranked_keep(&mut acc, keep_target);
                                                }
                                            }
                                        }
                                        blk_idx = end_blk;
                                    }
                                    return Ok((
                                        acc,
                                        cnt,
                                        blk_buf,
                                        ph_raw_buf,
                                        pending,
                                        ev_buf,
                                        ev_comp_buf,
                                        spot_scratch,
                                    ));
                                }
                            }

                            // Path 3: Fallback bulk player stream + `EventSuperchunkCursor`.
                            let mut ev_cursor = EventSuperchunkCursor::new(seg);
                            let mut flush_err: Option<crate::error::StatsError> = None;
                            pending.clear();

                            let flush_pending = |pending: &mut Vec<PlayerHandRec>,
                                                 acc: &mut Vec<RankedHandRef>,
                                                 cnt: &mut u64,
                                                 ev_cursor: &mut EventSuperchunkCursor<'_>,
                                                 spot_scratch: &mut Option<crate::vm::HandScratch>,
                                                 flush_err: &mut Option<crate::error::StatsError>| {
                                if pending.is_empty() || flush_err.is_some() {
                                    pending.clear();
                                    return;
                                }
                                pending.sort_unstable_by_key(|r| r.hand_local_idx);
                                let last_b = pending
                                    .last()
                                    .map_or(0, |r| seg.event_block_for_hand_idx(r.hand_local_idx));
                                let total_p = pending.len();
                                for (idx_p, rec) in pending.drain(..).enumerate() {
                                    if (idx_p & 63) == 0 && pot_poll_cancel(&cancel_flag, cancel) {
                                        *flush_err = Some(crate::error::StatsError::Cancelled);
                                        break;
                                    }
                                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                        continue;
                                    };
                                    let events = match ev_cursor.read_for_hand(
                                        hand,
                                        rec.hand_local_idx,
                                        total_p.saturating_sub(idx_p + 1),
                                        last_b,
                                        || pot_poll_cancel(&cancel_flag, cancel),
                                    ) {
                                        Ok(ev) => ev,
                                        Err(e) => {
                                            *flush_err = Some(e);
                                            break;
                                        }
                                    };
                                    if need_dec_stacks
                                        && !crate::vm::hand_matches_decision_stacks(
                                            hand,
                                            &rec,
                                            events,
                                            &compiled_filter,
                                        )
                                    {
                                        continue;
                                    }
                                    let a = analyze_hand(
                                        hand,
                                        &rec,
                                        events,
                                        spec.stack_basis,
                                        allin_mode,
                                        strength_street_opt,
                                    );
                                    if !passes_full_spec(&a, spec, required_stas_mask)
                                        || !passes_stage_x_filter(
                                            stage_base.as_ref(),
                                            seg,
                                            hand,
                                            &rec,
                                            &a,
                                            spec,
                                        )
                                        || !passes_spot_stat(
                                            spot_rt.as_ref(),
                                            spot_scratch,
                                            hand,
                                            &rec,
                                            events,
                                        )
                                    {
                                        continue;
                                    }
                                    if let Some(d) = drill {
                                        if !matches_drill(&a, d) {
                                            continue;
                                        }
                                    }
                                    let score = sort_key_for_hand(&a, hand.timestamp_utc, sort);
                                    *cnt += 1;
                                    acc.push(RankedHandRef {
                                        score,
                                        hand_uid: hand.hand_uid,
                                        seg_idx,
                                        rec,
                                    });
                                    trim_ranked_keep(acc, keep_target);
                                }
                                pending.clear();
                            };

                            seg.for_each_player_block_bulk_cancellable(
                                Some(&cancel_flag),
                                &mut blk_buf,
                                &mut ph_raw_buf,
                                |blk| {
                                    if flush_err.is_some() {
                                        return;
                                    }
                                    if pot_poll_cancel(&cancel_flag, cancel) {
                                        flush_err = Some(crate::error::StatsError::Cancelled);
                                        return;
                                    }
                                    for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                        if (idx_b & 63) == 0 && pot_poll_cancel(&cancel_flag, cancel)
                                        {
                                            flush_err = Some(crate::error::StatsError::Cancelled);
                                            return;
                                        }
                                        if has_tombstones && tombstoned.contains(&raw_rec.upload_id)
                                        {
                                            continue;
                                        }
                                        if let Some(ref m) = large_matcher {
                                            if !m.contains_player(raw_rec.player_id) {
                                                continue;
                                            }
                                        }
                                        if req_pf_flags != 0
                                            && (raw_rec.preflop_flags & req_pf_flags)
                                                != req_pf_flags
                                        {
                                            continue;
                                        }
                                        let Some(hand) = hands.get(raw_rec.hand_local_idx as usize)
                                        else {
                                            continue;
                                        };
                                        if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                            continue;
                                        }
                                        if let Some(ref m) = large_matcher {
                                            if !m.matches(raw_rec.player_id, hand.timestamp_utc) {
                                                continue;
                                            }
                                        }
                                        if !compiled_filter.matches_hand_non_card(hand, &raw_rec) {
                                            continue;
                                        }
                                        let mut rec = raw_rec;
                                        if has_overlays {
                                            overlays.apply(&mut rec);
                                        }
                                        if need_hole_cards && rec.hole_len < 2 {
                                            continue;
                                        }
                                        if let Some(pos_str) = drill_pos_filter {
                                            if !Position::from_u8(canonical_hero_position(
                                                hand, &rec,
                                            ))
                                            .as_str()
                                            .eq_ignore_ascii_case(pos_str)
                                            {
                                                continue;
                                            }
                                        }
                                        if !passes_cheap_prefilter(hand, &rec, spec) {
                                            continue;
                                        }
                                        if !is_v2 {
                                            let events = seg.hand_events(hand);
                                            if need_dec_stacks
                                                && !crate::vm::hand_matches_decision_stacks(
                                                    hand,
                                                    &rec,
                                                    events,
                                                    &compiled_filter,
                                                )
                                            {
                                                continue;
                                            }
                                            let a = analyze_hand(
                                                hand,
                                                &rec,
                                                events,
                                                spec.stack_basis,
                                                allin_mode,
                                                strength_street_opt,
                                            );
                                            if !passes_full_spec(&a, spec, required_stas_mask)
                                                || !passes_stage_x_filter(
                                                    stage_base.as_ref(),
                                                    seg,
                                                    hand,
                                                    &rec,
                                                    &a,
                                                    spec,
                                                )
                                                || !passes_spot_stat(
                                                    spot_rt.as_ref(),
                                                    &mut spot_scratch,
                                                    hand,
                                                    &rec,
                                                    events,
                                                )
                                            {
                                                continue;
                                            }
                                            if let Some(d) = drill {
                                                if !matches_drill(&a, d) {
                                                    continue;
                                                }
                                            }
                                            let score =
                                                sort_key_for_hand(&a, hand.timestamp_utc, sort);
                                            cnt += 1;
                                            acc.push(RankedHandRef {
                                                score,
                                                hand_uid: hand.hand_uid,
                                                seg_idx,
                                                rec,
                                            });
                                            trim_ranked_keep(&mut acc, keep_target);
                                        } else {
                                            pending.push(rec);
                                            if pending.len() >= ALL_PLAYERS_FLUSH_RECS {
                                                flush_pending(
                                                    &mut pending,
                                                    &mut acc,
                                                    &mut cnt,
                                                    &mut ev_cursor,
                                                    &mut spot_scratch,
                                                    &mut flush_err,
                                                );
                                                if flush_err.is_some() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                },
                            )?;
                            flush_pending(
                                &mut pending,
                                &mut acc,
                                &mut cnt,
                                &mut ev_cursor,
                                &mut spot_scratch,
                                &mut flush_err,
                            );
                            if let Some(e) = flush_err {
                                return Err(e);
                            }
                            Ok((
                                acc,
                                cnt,
                                blk_buf,
                                ph_raw_buf,
                                pending,
                                ev_buf,
                                ev_comp_buf,
                                spot_scratch,
                            ))
                        },
                    )
                    .try_reduce(
                        || {
                            (
                                Vec::new(),
                                0u64,
                                Vec::new(),
                                Vec::new(),
                                Vec::new(),
                                Vec::new(),
                                Vec::new(),
                                None,
                            )
                        },
                        |(mut a, ca, b1, b2, b3, b4, b5, _), (mut b, cb, _, _, _, _, _, _)| {
                            a.append(&mut b);
                            trim_ranked_keep(&mut a, keep_target);
                            Ok((a, ca + cb, b1, b2, b3, b4, b5, None))
                        },
                    )
                    .map(|(v, total, _, _, _, _, _, _)| (v, Some(total)))
            })?
        }
    };

    // Sort globally descending by score with full deterministic tie-breaking on (hand_uid, player_id, seat_idx)
    if ranked.len() >= 16_384 {
        stats_pool().install(|| {
            ranked.par_sort_unstable_by(cmp_ranked_desc);
        });
    } else {
        ranked.sort_unstable_by(cmp_ranked_desc);
    }
    // Dedup same (hand_uid, player_id, seat_idx) in case of multi-segment overlap
    ranked.dedup_by_key(|r| (r.hand_uid, r.rec.player_id, r.rec.seat_idx));

    let total_count = exact_all_count.map_or(ranked.len() as u64, |c| c.max(ranked.len() as u64));
    Ok((
        ranked,
        total_count,
        used_hot_seats.load(AtomicOrdering::Relaxed),
    ))
}

/// Cooperatively cancellable variant of [`query_pot_report_hands`].
#[allow(clippy::too_many_arguments)]
pub fn query_pot_report_hands_cancellable<F>(
    db: &Database,
    subject: &Subject,
    spec: &PotReportSpec,
    drill: Option<&PotBucketDrill>,
    sort: PotHandsSort,
    offset: usize,
    limit: usize,
    is_cancelled: &F,
) -> Result<PotHandsPageResult>
where
    F: Fn() -> bool + Sync,
{
    let t0 = Instant::now();
    let offset = offset.min(100_000);
    let limit = limit.clamp(1, 500);
    let keep_target = offset.saturating_add(limit).saturating_add(1).max(2_000);
    let (ranked, total_count, used_hot_seats) = rank_pot_report_hands_cancellable(
        db,
        subject,
        spec,
        drill,
        sort,
        RankTarget::PlayerRows(keep_target),
        false,
        is_cancelled,
    )?;

    let segs = db.segments();
    let allin_mode = spec.filter.allin_mode;
    let end = offset.saturating_add(limit).min(ranked.len());
    let has_more = (end as u64) < total_count && end > offset;

    let mut items = Vec::with_capacity(end.saturating_sub(offset));
    if offset < end {
        let page_slice = &ranked[offset..end];
        let mut order: Vec<usize> = (0..page_slice.len()).collect();
        order.sort_unstable_by_key(|&i| (page_slice[i].seg_idx, page_slice[i].rec.hand_local_idx));
        let mut slots: Vec<Option<PotTopHand>> = vec![None; page_slice.len()];
        let mut ev_buf = Vec::<EventV2Rec>::new();
        let mut cur_blk_seg: Option<(u32, usize, u64, usize)> = None;
        let mut card_cache: HashMap<u64, Vec<PlayerHandRec>> = HashMap::new();
        for orig_i in order {
            let r = &page_slice[orig_i];
            let Some(seg) = segs.get(r.seg_idx as usize) else {
                continue;
            };
            let hands = seg.hands();
            let Some(hand) = hands.get(r.rec.hand_local_idx as usize) else {
                continue;
            };
            let is_v2 = seg.is_v2();
            let mut blk_opt = cur_blk_seg.and_then(|(si, b, off, len)| {
                if si == r.seg_idx {
                    Some((b, off, len))
                } else {
                    None
                }
            });
            let events = resolve_hand_events(
                seg,
                hand,
                r.rec.hand_local_idx,
                is_v2,
                &mut blk_opt,
                &mut ev_buf,
            )?;
            cur_blk_seg = blk_opt.map(|(b, off, len)| (r.seg_idx, b, off, len));
            let mut rec = r.rec;
            if used_hot_seats && rec.hole_len > 0 {
                let ps = card_cache.entry(r.hand_uid).or_insert_with(|| {
                    db.get_hand_summary_by_uid(r.hand_uid)
                        .ok()
                        .flatten()
                        .map(|(_, ps)| ps)
                        .unwrap_or_default()
                });
                if let Some(full) = ps.iter().find(|p| p.seat_idx == rec.seat_idx) {
                    rec.hole_cards = full.hole_cards;
                    rec.hole_len = full.hole_len;
                    rec.seat_no = full.seat_no;
                }
            }
            let a = analyze_hand(hand, &rec, events, spec.stack_basis, allin_mode, None);
            slots[orig_i] = Some(make_top_hand(hand, &rec, &a));
        }
        items.extend(slots.into_iter().flatten());
    }

    Ok(PotHandsPageResult {
        eval_ms: round1(t0.elapsed().as_secs_f64() * 1000.0),
        total_count,
        offset,
        limit,
        has_more,
        items,
    })
}

/// Cooperatively cancellable extraction of up to `50_000` deduplicated `hand_uid`s
/// matching a Pots Report filter + optional row drilldown (without hydrating full hand rows).
#[allow(clippy::too_many_arguments)]
pub fn query_pot_report_hand_uids_cancellable<F>(
    db: &Database,
    subject: &Subject,
    spec: &PotReportSpec,
    drill: Option<&PotBucketDrill>,
    sort: PotHandsSort,
    limit: usize,
    only_with_hole_cards: bool,
    is_cancelled: &F,
) -> Result<(Vec<u64>, u64)>
where
    F: Fn() -> bool + Sync,
{
    let limit = limit.clamp(1, 50_000);
    let (ranked, total_count, _) = rank_pot_report_hands_cancellable(
        db,
        subject,
        spec,
        drill,
        sort,
        RankTarget::UniqueHands(limit.max(2_000)),
        only_with_hole_cards,
        is_cancelled,
    )?;
    let mut seen = HashSet::with_capacity(limit.min(ranked.len()));
    let mut uids = Vec::with_capacity(limit.min(ranked.len()));
    for r in ranked {
        if seen.insert(r.hand_uid) {
            uids.push(r.hand_uid);
            if uids.len() >= limit {
                break;
            }
        }
    }
    Ok((uids, total_count))
}

/// Load all hands played by `subject` in a single `(room_id, tournament_hash)` tournament
/// in chronological ascending order (with same-timestamp continuous-stack tie breaking)
/// so the UI can play an entire tournament or jump straight to late stage inside the Replayer.
pub fn collect_tournament_hands(
    db: &Database,
    subject: &Subject,
    room_id: u8,
    tournament_hash: u64,
    limit: usize,
) -> Result<Vec<PotTopHand>> {
    collect_tournament_hands_with_tail(db, subject, room_id, tournament_hash, limit, false)
}

pub fn collect_tournament_hands_with_tail(
    db: &Database,
    subject: &Subject,
    room_id: u8,
    tournament_hash: u64,
    limit: usize,
    tail: bool,
) -> Result<Vec<PotTopHand>> {
    if tournament_hash == 0 {
        return Ok(Vec::new());
    }
    let Some(members) = subject.explicit_members() else {
        return Ok(Vec::new());
    };
    if members.is_empty() {
        return Ok(Vec::new());
    }

    let limit = limit.clamp(1, 5_000);
    let tombstoned = load_tombstoned_set(db)?;
    let has_tombstones = !tombstoned.is_empty();
    let room_bit = if room_id < 32 { 1u32 << room_id } else { 0 };
    let has_overlays = db_has_live_overlays(db);
    let overlay_view = if has_overlays {
        Some(db.card_overlay_view())
    } else {
        None
    };

    struct CollectedItem {
        hand_uid: u64,
        player_id: u64,
        seat_idx: u8,
        timestamp_utc: i64,
        starting_stack: Units,
        final_stack: Units,
        row: PotTopHand,
    }

    let member_matcher = ExplicitMemberMatcher::from_members(&members);
    let candidate_segs: Vec<&SegmentReader> = db
        .segments()
        .iter()
        .filter(|seg| {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                return false;
            }
            if hdr.n_hands == 0 || !seg.has_tournament_hashes() {
                return false;
            }
            if room_bit != 0 && hdr.room_mask != 0 && (hdr.room_mask & room_bit) == 0 {
                return false;
            }
            true
        })
        .collect();
    if candidate_segs.is_empty() {
        return Ok(Vec::new());
    }

    // Parallel zero-copy mmap scan of `tournament_hashes.bin` (8 B/hand, zero Zstd!) to prune
    // ~99% of segments in ~1-2 ms, then sparse `read_player_positions_ephemeral` for matched hands!
    let mut items: Vec<CollectedItem> = stats_pool().install(|| {
        candidate_segs
            .into_par_iter()
            .try_fold(Vec::<CollectedItem>::new, |mut local_items, seg| -> Result<_> {
                let hands = seg.hands();
                let mut matched_hands: Vec<u32> = Vec::new();
                if let Some(hashes) = seg.tournament_hashes_slice() {
                    for (h_idx, &th) in hashes.iter().enumerate() {
                        if th == tournament_hash {
                            if let Some(hand) = hands.get(h_idx) {
                                if hand.room_id == room_id
                                    && !(has_tombstones && tombstoned.contains(&hand.upload_id))
                                {
                                    matched_hands.push(h_idx as u32);
                                }
                            }
                        }
                    }
                } else {
                    for (h_idx, hand) in hands.iter().enumerate() {
                        if hand.room_id == room_id
                            && !(has_tombstones && tombstoned.contains(&hand.upload_id))
                            && seg.tournament_hash(h_idx as u32) == tournament_hash
                        {
                            matched_hands.push(h_idx as u32);
                        }
                    }
                }
                if matched_hands.is_empty() {
                    return Ok(local_items);
                }

                let mut recs: Vec<PlayerHandRec> = if let Some((offsets, positions)) =
                    seg.hand_players_index().filter(|_| matched_hands.len() <= 512)
                {
                    let n_hands = seg.header().n_hands as usize;
                    let mut wanted_pos: Vec<u32> = Vec::with_capacity(matched_hands.len() * 6);
                    let mut spans_ok = true;
                    for &h_idx in &matched_hands {
                        let i = h_idx as usize;
                        if i >= n_hands {
                            spans_ok = false;
                            break;
                        }
                        let start = offsets[i] as usize;
                        let end = offsets[i + 1] as usize;
                        if start > end || end > positions.len() {
                            spans_ok = false;
                            break;
                        }
                        wanted_pos.extend_from_slice(&positions[start..end]);
                    }
                    if spans_ok {
                        let raw_recs = seg.read_player_positions_ephemeral(&wanted_pos)?;
                        let mut out = Vec::with_capacity(matched_hands.len() * 2);
                        for raw_rec in raw_recs {
                            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                continue;
                            }
                            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                continue;
                            };
                            if member_matcher.matches(raw_rec.player_id, hand.timestamp_utc) {
                                out.push(raw_rec);
                            }
                        }
                        out
                    } else {
                        let mut block_cache: HashMap<(u32, usize), Vec<PlayerHandRec>> =
                            HashMap::new();
                        let mut out = Vec::with_capacity(matched_hands.len() * 2);
                        for &h_idx in &matched_hands {
                            let Some(hand) = hands.get(h_idx as usize) else {
                                continue;
                            };
                            for raw_rec in seg.hand_players_ephemeral_cached(h_idx, &mut block_cache)
                            {
                                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                    continue;
                                }
                                if member_matcher.matches(raw_rec.player_id, hand.timestamp_utc) {
                                    out.push(raw_rec);
                                }
                            }
                        }
                        out
                    }
                } else {
                    let matched_set: HashSet<u32> = matched_hands.iter().copied().collect();
                    let mut blk_buf = Vec::<PlayerHandRec>::with_capacity(4096);
                    let mut raw_buf = Vec::<u8>::new();
                    let mut streamed = Vec::new();
                    seg.for_each_player_block_bulk_cancellable(
                        None,
                        &mut blk_buf,
                        &mut raw_buf,
                        |blk| {
                            for &raw_rec in blk {
                                if !matched_set.contains(&raw_rec.hand_local_idx) {
                                    continue;
                                }
                                if !member_matcher.contains_player(raw_rec.player_id) {
                                    continue;
                                }
                                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                    continue;
                                }
                                let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                    continue;
                                };
                                if !member_matcher.matches(raw_rec.player_id, hand.timestamp_utc) {
                                    continue;
                                }
                                streamed.push(raw_rec);
                            }
                        },
                    )?;
                    streamed
                };

                if recs.is_empty() {
                    return Ok(local_items);
                }
                recs.sort_unstable_by_key(|r| (r.hand_local_idx, r.player_id, r.seat_idx));
                recs.dedup_by_key(|r| (r.hand_local_idx, r.player_id, r.seat_idx));

                let pot_meta = pot_meta_sidecar::load_pot_meta(seg);
                let mut ev_cursor = EventSuperchunkCursor::new(seg);
                let last_b = recs
                    .last()
                    .map_or(0, |r| seg.event_block_for_hand_idx(r.hand_local_idx));
                let total_r = recs.len();
                for (idx_r, mut rec) in recs.into_iter().enumerate() {
                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                        continue;
                    };
                    if let Some(ref ov) = overlay_view {
                        ov.apply(&mut rec);
                    }
                    let a = if let Some(ref meta) = pot_meta {
                        if let Some(a_fast) = analyze_seat_from_pot_meta(
                            hand,
                            &rec,
                            meta,
                            rec.hand_local_idx as usize,
                            PotReportStackBasis::Effective,
                            None,
                        ) {
                            a_fast
                        } else {
                            let events = ev_cursor.read_for_hand(
                                hand,
                                rec.hand_local_idx,
                                total_r.saturating_sub(idx_r + 1),
                                last_b,
                                || false,
                            )?;
                            analyze_hand(
                                hand,
                                &rec,
                                events,
                                PotReportStackBasis::Effective,
                                AllInMode::Strict,
                                None,
                            )
                        }
                    } else {
                        let events = ev_cursor.read_for_hand(
                            hand,
                            rec.hand_local_idx,
                            total_r.saturating_sub(idx_r + 1),
                            last_b,
                            || false,
                        )?;
                        analyze_hand(
                            hand,
                            &rec,
                            events,
                            PotReportStackBasis::Effective,
                            AllInMode::Strict,
                            None,
                        )
                    };
                    local_items.push(CollectedItem {
                        hand_uid: hand.hand_uid,
                        player_id: rec.player_id,
                        seat_idx: rec.seat_idx,
                        timestamp_utc: hand.timestamp_utc,
                        starting_stack: rec.starting_stack,
                        final_stack: rec.starting_stack.saturating_add(rec.net_units),
                        row: make_top_hand(hand, &rec, &a),
                    });
                }
                Ok(local_items)
            })
            .try_reduce(Vec::new, |mut a, b| {
                a.extend(b);
                Ok(a)
            })
    })?;

    if items.is_empty() {
        return Ok(Vec::new());
    }
    items.sort_unstable_by_key(|x| (x.timestamp_utc, x.hand_uid, x.player_id, x.seat_idx));
    items.dedup_by_key(|x| (x.hand_uid, x.player_id, x.seat_idx));

    // Break same-timestamp ties via stack continuity (`cur.starting_stack == prev.final_stack`).
    let mut r_start = 0usize;
    while r_start < items.len() {
        let ts = items[r_start].timestamp_utc;
        let mut r_end = r_start + 1;
        while r_end < items.len() && items[r_end].timestamp_utc == ts {
            r_end += 1;
        }
        if r_end - r_start > 1 {
            let mut anchor = if r_start > 0 {
                Some(items[r_start - 1].final_stack)
            } else {
                None
            };
            let mut pos = r_start;
            if anchor.is_none() {
                let mut best_head = None;
                for i in r_start..r_end {
                    let has_pred = (r_start..r_end).any(|j| {
                        j != i
                            && items[j].final_stack > MTT_BUST_TOL_UNITS
                            && (items[i].starting_stack - items[j].final_stack).abs()
                                <= MTT_BUST_TOL_UNITS
                    });
                    let has_succ = (r_start..r_end).any(|j| {
                        j != i
                            && items[i].final_stack > MTT_BUST_TOL_UNITS
                            && (items[j].starting_stack - items[i].final_stack).abs()
                                <= MTT_BUST_TOL_UNITS
                    });
                    if !has_pred && has_succ {
                        best_head = Some(i);
                        break;
                    }
                }
                if let Some(h_idx) = best_head {
                    items.swap(r_start, h_idx);
                    anchor = Some(items[r_start].final_stack);
                    pos = r_start + 1;
                }
            }
            while pos < r_end {
                if let Some(prev_fin) = anchor {
                    if prev_fin > MTT_BUST_TOL_UNITS {
                        if let Some(found) = (pos..r_end).find(|&j| {
                            (items[j].starting_stack - prev_fin).abs() <= MTT_BUST_TOL_UNITS
                        }) {
                            items.swap(pos, found);
                        }
                    }
                }
                anchor = Some(items[pos].final_stack);
                pos += 1;
            }
        }
        r_start = r_end;
    }

    if items.len() > limit {
        if tail {
            let drop_n = items.len() - limit;
            items.drain(..drop_n);
        } else {
            items.truncate(limit);
        }
    }
    Ok(items.into_iter().map(|x| x.row).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AliasMember;
    use pd_model::{
        canonicalize_and_verify, BoardSet, Currency, GameType, HoleCards, RawEvent, RawParsedHand,
        RawSeat, Room, Street,
    };
    use std::time::{SystemTime, UNIX_EPOCH};

    fn zero_hand() -> HandRec {
        HandRec {
            hand_uid: 0,
            dedup_key: 0,
            timestamp_utc: 0,
            sb_units: 0,
            bb_units: 0,
            ante_units: 0,
            straddle_units: 0,
            rake_units: 0,
            splash_units: 0,
            event_offset: 0,
            upload_id: 0,
            flags: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            event_count: 0,
            tournament_level: 0,
            room_id: 0,
            game_type: 0,
            format: 0,
            currency: 0,
            table_max: 0,
            n_players: 0,
            button_seat: 0,
            num_boards: 0,
            board_lens: [0; 3],
            buyin_currency: 0,
            boards: [0xFF; 15],
            _pad1: 0,
            board_texture_bits: 0,
            raw_entry_idx: 0,
        }
    }

    fn zero_player() -> PlayerHandRec {
        PlayerHandRec {
            player_id: 0,
            hand_uid: 0,
            hand_local_idx: 0,
            upload_id: 0,
            starting_stack: 0,
            bounty_units: 0,
            net_units: 0,
            ev_net_units: 0,
            rake_units: 0,
            splash_units: 0,
            preflop_flags: 0,
            seat_idx: 0,
            seat_no: 0,
            position: 0,
            hole_len: 0,
            hole_cards: [0xFF; 6],
            flop_hand_class: 0,
            turn_hand_class: 0,
            river_hand_class: 0,
            _pad: [0; 3],
        }
    }

    fn zero_event() -> EventV2Rec {
        EventV2Rec {
            actor_seat: 0,
            street: 0,
            action: 0,
            action_num_on_street: 0,
            active_players_with_chips: 0,
            players_in_pot: 0,
            aggressor_seat: 0,
            board_idx: 0,
            flags: 0,
            time_ms: 0,
            amount: 0,
            total_street_bet: 0,
            effective_amount: 0,
            pot_before: 0,
            street_initial_pot: 0,
            prev_bet_increment: 0,
            own_stack_before: 0,
            eff_stack_at_decision: 0,
            eff_stack_vpiped: 0,
            actor_invested_before: 0,
        }
    }

    #[test]
    fn canonical_stas_filters_all_six_and_edge_cases() {
        let bb: i64 = 700_000;

        // 1. Real WPN hand pattern: Hero (31 bb) calls 12.7 bb vs 3 short-stack preflop all-ins (12 bb each).
        // `active_players_at_flop == 1` -> `AllinPf = true`, excluded from `Net2To13`/`Net13To30`/`NetGt30`/`Way3Flop`,
        // AND excluded from `postflop_net_bb` / `BucketAcc.saw_flop_count`!
        let mut h1 = zero_hand();
        h1.hand_uid = 1;
        h1.bb_units = bb;
        h1.n_players = 4;
        h1.board_lens[0] = 5;
        h1.format = GameFormat::Mtt as u8;

        let mut hero1 = zero_player();
        hero1.seat_idx = 1;
        hero1.position = Position::Hj as u8;
        hero1.starting_stack = 31 * bb;
        hero1.net_units = 36 * bb;
        hero1.preflop_flags = pf_flags::VPIP
            | pf_flags::SAW_FLOP
            | pf_flags::WENT_TO_SD
            | pf_flags::WON_AT_SD
            | pf_flags::WON_ANY_POT;

        let mk_shove = |seat: u8, amt: i64| -> EventV2Rec {
            let mut e = zero_event();
            e.street = 0;
            e.actor_seat = seat;
            e.action = ActionKind::Raise as u8;
            e.amount = amt;
            e.own_stack_before = amt;
            e.flags = ev_flags::STRICT_ALLIN;
            e
        };
        let mut call1 = zero_event();
        call1.street = 0;
        call1.actor_seat = 1;
        call1.action = ActionKind::Call as u8;
        call1.amount = 12 * bb;
        call1.own_stack_before = 31 * bb;

        let mut call2 = zero_event();
        call2.street = 0;
        call2.actor_seat = 1;
        call2.action = ActionKind::Call as u8;
        call2.amount = (7 * bb) / 10;
        call2.own_stack_before = 19 * bb;

        let a1 = analyze_hand(
            &h1,
            &hero1,
            &[
                mk_shove(0, 12 * bb),
                call1,
                mk_shove(2, (127 * bb) / 10),
                mk_shove(3, 11 * bb),
                call2,
            ],
            PotReportStackBasis::Effective,
            AllInMode::Strict,
            None,
        );
        assert!(a1.allin_preflop, "AA 31bb vs 3x12bb must be allin_preflop");
        assert_ne!(a1.stas_mask & StasFilterTag::AllinPf.bit(), 0);
        assert_eq!(a1.stas_mask & StasFilterTag::Net2To13.bit(), 0);
        assert_eq!(a1.stas_mask & StasFilterTag::Net13To30.bit(), 0);
        assert_eq!(a1.stas_mask & StasFilterTag::NetGt30.bit(), 0);
        assert_eq!(a1.stas_mask & StasFilterTag::Way3Flop.bit(), 0);
        assert_eq!(a1.postflop_net_bb, 0.0, "preflop all-in has 0 postflop_net_bb");

        let mut acc = BucketAcc::new();
        acc.add(&a1, 10);
        assert_eq!(
            acc.saw_flop_count, 0,
            "preflop all-in must NOT increment postflop saw_flop_count/wtsd/wwsf"
        );

        // 2. Uncalled preflop shove (`saw_flop == false`, won 40 bb preflop): NOT AllinPf, YES NetGt30!
        let mut h2 = zero_hand();
        h2.hand_uid = 2;
        h2.bb_units = bb;
        h2.n_players = 2;
        h2.board_lens[0] = 0;
        let mut hero2 = zero_player();
        hero2.seat_idx = 0;
        hero2.starting_stack = 80 * bb;
        hero2.net_units = 35 * bb;
        hero2.preflop_flags = pf_flags::VPIP | pf_flags::PFR | pf_flags::WON_ANY_POT;
        let shove_uncalled = mk_shove(0, 80 * bb);
        let mut opp_fold = zero_event();
        opp_fold.street = 0;
        opp_fold.actor_seat = 1;
        opp_fold.action = ActionKind::Fold as u8;
        let mut uncalled_ret = zero_event();
        uncalled_ret.street = 0;
        uncalled_ret.actor_seat = 0;
        uncalled_ret.action = ActionKind::UncalledReturn as u8;
        uncalled_ret.amount = 45 * bb;

        let a2 = analyze_hand(
            &h2,
            &hero2,
            &[shove_uncalled, opp_fold, uncalled_ret],
            PotReportStackBasis::Effective,
            AllInMode::H2n15Bb,
            None,
        );
        assert!(!a2.allin_preflop, "uncalled shove without flop is NOT allin_pf");
        assert_eq!(a2.stas_mask & StasFilterTag::AllinPf.bit(), 0);
        assert_ne!(
            a2.stas_mask & StasFilterTag::NetGt30.bit(),
            0,
            "NetGt30 does NOT require saw_flop"
        );
        assert_eq!(a2.stas_mask & StasFilterTag::Net2To13.bit(), 0);
        assert_eq!(a2.stas_mask & StasFilterTag::Net13To30.bit(), 0);

        // 3. Multiway postflop with 1 shortstack all-in preflop + 2 deep players (`coinpoker#6528350023`):
        // `active_players_at_flop == 2` -> NOT AllinPf, YES Way3Flop, YES Net13To30 (net = +22 bb)!
        // Also tests `H2n15Bb` does NOT pollute `allin_pf`.
        let mut h3 = zero_hand();
        h3.hand_uid = 3;
        h3.bb_units = bb;
        h3.n_players = 3;
        h3.board_lens[0] = 5;
        let mut hero3 = zero_player();
        hero3.seat_idx = 0;
        hero3.starting_stack = 50 * bb;
        hero3.net_units = 22 * bb;
        hero3.preflop_flags =
            pf_flags::VPIP | pf_flags::SAW_FLOP | pf_flags::WENT_TO_SD | pf_flags::WON_ANY_POT;
        let mut hero_pf = zero_event();
        hero_pf.street = 0;
        hero_pf.actor_seat = 0;
        hero_pf.action = ActionKind::Raise as u8;
        hero_pf.amount = 8 * bb;
        hero_pf.own_stack_before = 50 * bb;
        hero_pf.flags = ev_flags::H2N_ALLIN_15BB; // must be ignored for strict allin_pf!
        let mut v1_call = zero_event();
        v1_call.street = 0;
        v1_call.actor_seat = 1;
        v1_call.action = ActionKind::Call as u8;
        v1_call.amount = 8 * bb;
        v1_call.own_stack_before = 50 * bb;
        let mut flop_chk = zero_event();
        flop_chk.street = 1;
        flop_chk.actor_seat = 0;
        flop_chk.action = ActionKind::Check as u8;
        flop_chk.players_in_pot = 3;

        let a3 = analyze_hand(
            &h3,
            &hero3,
            &[hero_pf, v1_call, mk_shove(2, 6 * bb), flop_chk],
            PotReportStackBasis::Effective,
            AllInMode::H2n15Bb,
            None,
        );
        assert!(!a3.allin_preflop, "2 deep players behind short all-in is NOT allin_pf");
        assert_ne!(a3.stas_mask & StasFilterTag::Way3Flop.bit(), 0);
        assert_ne!(a3.stas_mask & StasFilterTag::Net13To30.bit(), 0);
        assert_eq!(a3.stas_mask & StasFilterTag::Net2To13.bit(), 0);
        assert!(a3.wwsf_won, "postflop saw_flop + WON_ANY_POT => wwsf_won");

        // 4. Net2To13 (saw flop, lost -8 bb) and Bust (MTT with starting_stack + net <= 100 units)
        let mut h4 = zero_hand();
        h4.hand_uid = 4;
        h4.bb_units = bb;
        h4.n_players = 2;
        h4.board_lens[0] = 3;
        h4.format = GameFormat::Pko as u8;
        let mut hero4 = zero_player();
        hero4.seat_idx = 0;
        hero4.starting_stack = 8 * bb;
        hero4.net_units = -8 * bb + 50; // odd-cent 0.005 chip remainder <= 100 -> still Bust!
        hero4.preflop_flags = pf_flags::VPIP | pf_flags::SAW_FLOP;
        let mut fbet = zero_event();
        fbet.street = 1;
        fbet.actor_seat = 0;
        fbet.action = ActionKind::Bet as u8;
        fbet.amount = 6 * bb;
        fbet.own_stack_before = 6 * bb;
        fbet.players_in_pot = 2;

        let a4 = analyze_hand(
            &h4,
            &hero4,
            &[fbet],
            PotReportStackBasis::Own,
            AllInMode::Strict,
            None,
        );
        assert!(!a4.allin_preflop);
        assert_ne!(a4.stas_mask & StasFilterTag::Net2To13.bit(), 0);
        assert_ne!(a4.stas_mask & StasFilterTag::Bust.bit(), 0);

        // 5. Verify serde backward compatibility aliases for saved presets
        assert_eq!(
            serde_json::from_str::<StasFilterTag>("\"inv_2_13\"").unwrap(),
            StasFilterTag::Net2To13
        );
        assert_eq!(
            serde_json::from_str::<StasFilterTag>("\"inv_13_24\"").unwrap(),
            StasFilterTag::Net13To30
        );
        assert_eq!(
            serde_json::from_str::<StasFilterTag>("\"inv_gt_30\"").unwrap(),
            StasFilterTag::NetGt30
        );
        assert_eq!(
            serde_json::to_string(&StasFilterTag::Net13To30).unwrap(),
            "\"net_13_30\""
        );
    }

    #[test]
    fn mtt_entries_timeline_reentry_late_reg_and_db_integration() {
        let bb: Units = 10_000;
        // Pure timeline test covering:
        // - Tourney 101: started at 100 bb -> busted -> re-entered at 40 bb (< 65 bb late reg)
        // - Tourney 102: started at EXACTLY 65.0 bb (strictly `< 65.0` => NOT late reg!), no re-entry
        // - Tourney 103: started BEFORE exact window (in -48h lookback) at 100 bb, continued in window at 18 bb
        //   => must NOT produce a fake 18 bb initial entry in window!
        let stubs = vec![
            MttHandStub {
                player_id: 1,
                room_id: Room::PokerStars as u8,
                game_format: GameFormat::Mtt as u8,
                buyin_cents: 10900,
                buyin_usd_cents: 10900,
                buyin_currency: Currency::Usd as u8,
                buyin_known: true,
                tournament_hash: 101,
                timestamp_utc: 10_000,
                hand_uid: 1,
                starting_stack: 100 * bb,
                final_stack: 0, // busted on hand 1 (-100bb)
                bb_units: bb,
                net_units: -100 * bb,
                ev_net_units: -50 * bb,
                went_to_sd: true,
                in_exact_window: true,
            },
            MttHandStub {
                player_id: 1,
                room_id: Room::PokerStars as u8,
                game_format: GameFormat::Mtt as u8,
                buyin_cents: 10900,
                buyin_usd_cents: 10900,
                buyin_currency: Currency::Usd as u8,
                buyin_known: true,
                tournament_hash: 101,
                timestamp_utc: 10_100,
                hand_uid: 2,
                starting_stack: 40 * bb, // re-entry (< 65 bb), won +5bb non-SD
                final_stack: 45 * bb,
                bb_units: bb,
                net_units: 5 * bb,
                ev_net_units: 5 * bb,
                went_to_sd: false,
                in_exact_window: true,
            },
            MttHandStub {
                player_id: 1,
                room_id: Room::PokerStars as u8,
                game_format: GameFormat::Mtt as u8,
                buyin_cents: 10900,
                buyin_usd_cents: 10900,
                buyin_currency: Currency::Usd as u8,
                buyin_known: true,
                tournament_hash: 102,
                timestamp_utc: 10_200,
                hand_uid: 3,
                starting_stack: 65 * bb, // exactly 65.0 bb => NOT late reg!
                final_stack: 70 * bb,
                bb_units: bb,
                net_units: 5 * bb,
                ev_net_units: 10 * bb,
                went_to_sd: false,
                in_exact_window: true,
            },
            MttHandStub {
                player_id: 1,
                room_id: Room::PokerStars as u8,
                game_format: GameFormat::Mtt as u8,
                buyin_cents: 10900,
                buyin_usd_cents: 10900,
                buyin_currency: Currency::Usd as u8,
                buyin_known: true,
                tournament_hash: 103,
                timestamp_utc: 5_000, // before exact window (lookback)
                hand_uid: 4,
                starting_stack: 100 * bb,
                final_stack: 18 * bb,
                bb_units: bb,
                net_units: -82 * bb,
                ev_net_units: -82 * bb,
                went_to_sd: false,
                in_exact_window: false,
            },
            MttHandStub {
                player_id: 1,
                room_id: Room::PokerStars as u8,
                game_format: GameFormat::Mtt as u8,
                buyin_cents: 10900,
                buyin_usd_cents: 10900,
                buyin_currency: Currency::Usd as u8,
                buyin_known: true,
                tournament_hash: 103,
                timestamp_utc: 10_300, // continuation inside exact window
                hand_uid: 5,
                starting_stack: 18 * bb,
                final_stack: 25 * bb,
                bb_units: bb,
                net_units: 7 * bb,
                ev_net_units: 7 * bb,
                went_to_sd: false,
                in_exact_window: true,
            },
        ];

        let summary = aggregate_mtt_stubs(stubs).expect("MTT summary must be Some");
        assert!(!summary.needs_backfill);
        assert_eq!(summary.unique_tournaments, 2);
        assert_eq!(summary.tournaments_with_reentry, 1);
        assert_eq!(summary.total_reentries, 1);
        assert_eq!(summary.total_entries, 3);
        assert_eq!(summary.reentry_tourney_pct, Some(50.0));
        assert_eq!(summary.reentry_rate_pct, Some(50.0));
        assert_eq!(summary.avg_bullets, Some(1.5));
        assert_eq!(summary.continuity_pct, Some(100.0));
        assert_eq!(summary.initial_entries.n, 2);
        assert_eq!(summary.initial_entries.hands, 3);
        assert_eq!(summary.initial_entries.bb_per_100, Some(-2933.33));
        assert_eq!(summary.initial_entries.ev_bb_per_100, Some(-1100.0));
        assert_eq!(summary.initial_entries.nsd_bb_per_100, Some(400.0));
        assert_eq!(summary.initial_entries.mean_start_stack_bb, Some(82.5));
        assert_eq!(summary.initial_entries.late_reg_count, 0);
        assert_eq!(summary.initial_entries.late_reg_pct, Some(0.0));
        assert_eq!(summary.reentries.n, 1);
        assert_eq!(summary.reentries.hands, 1);
        assert_eq!(summary.reentries.bb_per_100, Some(500.0));
        assert_eq!(summary.reentries.ev_bb_per_100, Some(500.0));
        assert_eq!(summary.reentries.nsd_bb_per_100, Some(500.0));
        assert_eq!(summary.reentries.mean_start_stack_bb, Some(40.0));
        assert_eq!(summary.reentries.late_reg_count, 1);
        assert_eq!(summary.reentries.late_reg_pct, Some(100.0));
        assert_eq!(summary.all_entries.n, 3);
        assert_eq!(summary.all_entries.hands, 4);
        assert_eq!(summary.all_entries.bb_per_100, Some(-2075.0));
        assert_eq!(summary.all_entries.ev_bb_per_100, Some(-700.0));
        assert_eq!(summary.all_entries.nsd_bb_per_100, Some(425.0));
        assert_eq!(summary.all_entries.late_reg_count, 1);

        // End-to-end DB integration test via `compute_mtt_entries`:
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pd_mtt_entries_test_{}_{nanos}",
            std::process::id()
        ));
        let mut db = Database::open_or_create(&dir).unwrap();

        let mk_tourney_hand = |hid: &str,
                               tid: Option<&str>,
                               ts: i64,
                               fmt: GameFormat,
                               hero_stack: Units,
                               hero_loses_all: bool| {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(
                0,
                &[
                    Card::parse("As").unwrap(),
                    Card::parse("Kd").unwrap(),
                    Card::parse("7c").unwrap(),
                    Card::parse("2h").unwrap(),
                    Card::parse("9s").unwrap(),
                ],
            );
            let opp_stack = hero_stack * 2;
            let events = if hero_loses_all {
                vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::Raise,
                        amount: hero_stack,
                        is_raise_to: true,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, hero_stack - bb),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, hero_stack * 2),
                ]
            } else {
                vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, bb * 2),
                ]
            };
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: hid.to_string(),
                tournament_id: tid.map(str::to_string),
                table_name: "T1".into(),
                game_type: GameType::Nlh,
                format: fmt,
                currency: Currency::Chips,
                table_max: 2,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 10_900,
                bounty_pool_cents: 0,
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
                buyin_currency: pd_model::Currency::Chips,
                buyin_known: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: hero_stack,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Kh"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Villain".into(),
                        starting_stack: opp_stack,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Qc Qd"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ],
                events,
                boards: bs,
                raw_text: format!("Hand #{hid}"),
            };
            canonicalize_and_verify(raw, 1, 1).expect("hand must verify")
        };

        let hands = vec![
            mk_tourney_hand("m1", Some("5001"), 1_700_000_100, GameFormat::Mtt, 50 * bb, true),
            mk_tourney_hand("m2", Some("5001"), 1_700_000_200, GameFormat::Mtt, 30 * bb, false),
            // BlastSpin must be excluded from MTT entry stats!
            mk_tourney_hand("s1", Some("9001"), 1_700_000_300, GameFormat::BlastSpin, 25 * bb, false),
        ];
        db.ingest_hands("mtt_test", hands, vec![]).unwrap();
        let hero_id = db
            .resolve_player_id(Room::PokerStars, "Hero")
            .unwrap()
            .unwrap();

        let res = compute_mtt_entries(&db, &Subject::player(hero_id), &QueryFilter::default())
            .unwrap()
            .expect("MTT entries must be computed");
        assert!(!res.needs_backfill);
        assert_eq!(res.unique_tournaments, 1);
        assert_eq!(res.total_reentries, 1);
        assert_eq!(res.total_entries, 2);
        assert_eq!(res.reentry_tourney_pct, Some(100.0));
        assert_eq!(res.initial_entries.mean_start_stack_bb, Some(50.0));
        assert_eq!(res.reentries.mean_start_stack_bb, Some(30.0));
        assert_eq!(res.all_entries.late_reg_count, 2);

        // AllPlayers returns None
        assert!(
            compute_mtt_entries(&db, &Subject::AllPlayers, &QueryFilter::default())
                .unwrap()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cash_vs_mtt_metrics_and_cached_hand_index_parity() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cash_dir = std::env::temp_dir().join(format!(
            "pd_pots_cash_test_{}_{nanos}",
            std::process::id()
        ));
        let mut cash_db = Database::open_or_create(&cash_dir).unwrap();
        let bb: Units = 20_000; // $2.00 BB (UNIT_SCALE = 10_000)

        let mk_cash_hand = |hid: &str, ts: i64, hero_wins: bool| {
            let mut bs = BoardSet::EMPTY;
            if hero_wins {
                bs.set_board(
                    0,
                    &[
                        Card::parse("As").unwrap(),
                        Card::parse("7d").unwrap(),
                        Card::parse("2c").unwrap(),
                    ],
                );
            } else {
                bs.set_board(
                    0,
                    &[
                        Card::parse("As").unwrap(),
                        Card::parse("7d").unwrap(),
                        Card::parse("2c").unwrap(),
                        Card::parse("9h").unwrap(),
                    ],
                );
            }
            let events = if hero_wins {
                // Villain raises to 3bb, Hero calls on BTN, Villain bets 4bb flop, Hero raises 12bb, Villain folds (non-SD)
                vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::Raise,
                        amount: 3 * bb,
                        is_raise_to: true,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 2 * bb),
                    RawEvent::simple(1, Street::Flop, ActionKind::Bet, 4 * bb),
                    RawEvent {
                        actor_seat: 2,
                        street: Street::Flop,
                        action: ActionKind::Raise,
                        amount: 12 * bb,
                        is_raise_to: true,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Flop, ActionKind::UncalledReturn, 8 * bb),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 14 * bb),
                ]
            } else {
                // Hero calls 3bb IP, folds turn (non-SD loss -7bb)
                vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::Raise,
                        amount: 3 * bb,
                        is_raise_to: true,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 2 * bb),
                    RawEvent::simple(1, Street::Flop, ActionKind::Bet, 4 * bb),
                    RawEvent::simple(2, Street::Flop, ActionKind::Call, 4 * bb),
                    RawEvent::simple(1, Street::Turn, ActionKind::Bet, 6 * bb),
                    RawEvent::simple(2, Street::Turn, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::Turn, ActionKind::UncalledReturn, 6 * bb),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 14 * bb),
                ]
            };
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: hid.to_string(),
                tournament_id: None,
                table_name: "NL200".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 2,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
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
                buyin_currency: pd_model::Currency::Chips,
                buyin_known: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Villain".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::EMPTY,
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Hero".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Kd"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events,
                boards: bs,
                raw_text: format!("Cash #{hid}"),
            };
            canonicalize_and_verify(raw, 1, 1).expect("cash hand must verify")
        };

        let cash_hands = vec![
            mk_cash_hand("c1", 1_700_000_100, true),  // +7bb = +$14.00
            mk_cash_hand("c2", 1_700_000_200, true),  // +7bb = +$14.00
            mk_cash_hand("c3", 1_700_000_300, false), // -7bb = -$14.00
        ];
        cash_db.ingest_hands("cash_test", cash_hands, vec![]).unwrap();
        let hero_id = cash_db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let subj = Subject::player(hero_id);
        let spec = PotReportSpec::default();

        let (res, opt_idx) =
            compute_pot_report_with_index(&cash_db, &subj, "Hero", &spec, None).unwrap();
        let idx = opt_idx.expect("cached index must be returned");
        assert_eq!(idx.hands.len(), 3);
        assert!(res.summary.is_cash);
        assert_eq!(res.summary.currency.as_deref(), Some("USD"));
        assert_eq!(res.summary.net_money, Some(14.0));
        assert_eq!(res.summary.nsd_bb_per_100, res.summary.bb_per_100);
        assert_eq!(res.summary.sd_bb_per_100, Some(0.0));

        // Saved dashboard JSON must omit `kpi_strip` & `Net bb`, include `Net $` & `Итого` last row
        let dash = pot_report_to_dashboard_json("Cash Test", &res);
        let blocks = dash["blocks"].as_array().unwrap();
        assert!(blocks.iter().all(|b| b["type"] != "kpi_strip"));
        let pos_block = blocks.iter().find(|b| b["id"] == "by_position").unwrap();
        let cols: Vec<&str> = pos_block["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["key"].as_str().unwrap())
            .collect();
        assert!(cols.contains(&"net_money"));
        assert!(!cols.contains(&"net_bb"));
        assert!(!cols.contains(&"sd_bb"));
        assert!(!cols.contains(&"std_dev"));
        assert_eq!(pos_block["rows"].as_array().unwrap().last().unwrap()["label"], "Итого");

        // Cached vs uncached query parity across sorts & drills
        let drills: Vec<Option<PotBucketDrill>> = vec![
            None,
            Some(PotBucketDrill::Position { position: "BB".into() }),
            Some(PotBucketDrill::StackBucket { min_bb: Some(80.0), max_bb: Some(120.0) }),
            Some(PotBucketDrill::PotBucket { min_bb: Some(10.0), max_bb: Some(25.0) }),
            Some(PotBucketDrill::StasTag { tag: StasFilterTag::Net2To13 }),
            Some(PotBucketDrill::PotTypeRow { key: "srp_hu".into() }),
        ];
        let sorts = [
            PotHandsSort::WonDesc,
            PotHandsSort::LostAsc,
            PotHandsSort::EvBbDesc,
            PotHandsSort::EvBbAsc,
            PotHandsSort::EvDiffDesc,
            PotHandsSort::EvDiffAsc,
            PotHandsSort::DateDesc,
        ];
        for drill in &drills {
            for &sort in &sorts {
                let cached =
                    query_cached_pot_hands(&cash_db, &idx, drill.as_ref(), sort, 0, 10).unwrap();
                let uncached =
                    query_pot_report_hands(&cash_db, &subj, &spec, drill.as_ref(), sort, 0, 10)
                        .unwrap();
                assert_eq!(cached.total_count, uncached.total_count, "count parity {:?} {:?}", drill, sort);
                let c_uids: Vec<u64> = cached.items.iter().map(|h| h.hand_uid).collect();
                let u_uids: Vec<u64> = uncached.items.iter().map(|h| h.hand_uid).collect();
                assert_eq!(c_uids, u_uids, "UID order parity {:?} {:?}", drill, sort);
            }
        }
        let _ = std::fs::remove_dir_all(&cash_dir);
    }

    #[test]
    fn pot_sample_floor_preserves_unique_hands_across_merges() {
        for cap in [1, 7, 40, 100] {
            let mut expected = Vec::new();
            let mut combined = BucketAcc::new();
            for batch in 0..5 {
                let mut local = BucketAcc::new();
                local.hands = 512;
                for i in 0..512 {
                    let item = (((i * 17 + batch) % 21) as f64, (i + batch * 23) % 173);
                    expected.push(item);
                    local.push_sample(item, cap);
                }
                combined.merge(local, cap);
            }
            expected.sort_unstable_by(cmp_sample_desc);
            let mut seen = HashSet::new();
            expected.retain(|&(_, uid)| seen.insert(uid));
            assert_eq!(combined.samples, expected[..cap]);
        }
        // Raw record count alone must never create a floor when the same
        // hand appears for multiple members of a cohort.
        let mut bucket = BucketAcc::new();
        for i in 0..6 {
            bucket.push_sample((i as f64, 1), 3);
        }
        // Trimming six players from the same pot leaves room for two smaller pots.
        bucket.push_sample((1.0, 2), 3);
        assert_eq!(bucket.sample_floor, None);
        bucket.push_sample((1.0, 3), 3);
        trim_top_samples(&mut bucket.samples, 3);
        assert_eq!(bucket.samples, [(5.0, 1), (1.0, 3), (1.0, 2)]);
    }

    #[test]
    fn pot_rank_windows_and_unique_ids_match_full_sort() {
        // Ties across seats and repeated UIDs across scores force multiple batches.
        let index = CachedPotHandIndex {
            hands: (0..512u32)
                .map(|i| CachedPotHand {
                    seg_idx: 0,
                    hand_local_idx: i / 8,
                    hand_uid: (i / 8) as u64,
                    player_id: (i % 4) as u64,
                    timestamp_utc: (i / 16) as i64,
                    net_units: 0,
                    pot_units: 0,
                    net_bb: ((i * 17) % 13) as f64,
                    ev_bb: 0.0,
                    postflop_net_bb: 0.0,
                    pot_bb: 0.0,
                    invested_bb: 0.0,
                    stack_bb: 0.0,
                    seat_idx: (i % 8) as u8,
                    hero_pos_u8: 0,
                    pot_type_u8: 0,
                    players_on_flop: 0,
                    stas_mask: 0,
                    br_stage_u8: 0,
                    n_players: 8,
                    flags: 0,
                    hole_len: if i % 3 == 0 { 0 } else { 2 },
                    strength_slot: None,
                    hole_cards: [0xff; 6],
                })
                .collect(),
        };
        for sort in [PotHandsSort::WonDesc, PotHandsSort::DateAsc] {
            for only_known in [false, true] {
                let rows = collect_cached_pot_matches(&index, None, sort, only_known);
                let mut ordered = rows.clone();
                ordered.sort_unstable_by(|a, b| cmp_cached_pot_match(&index, a, b));
                let mut seen = HashSet::new();
                let ids: Vec<_> = ordered
                    .iter()
                    .map(|&(_, idx)| index.hands[idx as usize].hand_uid)
                    .filter(|id| seen.insert(*id))
                    .collect();
                for limit in [0, 1, 4, 31, 64, 100] {
                    let (actual, count) =
                        query_cached_pot_hand_uids(&index, None, sort, limit, only_known);
                    assert_eq!(count, rows.len() as u64);
                    assert_eq!(actual, ids[..limit.clamp(1, ids.len())]);
                }
                for (start, end) in [(0, 1), (11, 72), (200, rows.len())] {
                    let mut partial = rows.clone();
                    rank_cached_window(&index, &mut partial, start, end);
                    assert_eq!(partial[start..end], ordered[start..end]);
                }
            }
        }
    }

    #[test]
    fn pot_intermediate_trims_preserve_best_ranks_across_batches() {
        let mut reference = Vec::new();
        let mut partial = Vec::new();
        let mut all = Vec::new();
        for i in 0..1024 {
            let row = RankedHandRef {
                score: ((i * 19) % 7) as f64,
                hand_uid: i,
                seg_idx: 0,
                rec: zero_player(),
            };
            all.push(row);
            reference.push(row);
            if reference.len() >= 124 {
                reference.sort_unstable_by(cmp_ranked_desc);
                reference.truncate(62);
            }
            partial.push(row);
            trim_ranked_keep(&mut partial, RankTarget::PlayerRows(31));
        }
        all.sort_unstable_by(cmp_ranked_desc);
        reference.sort_unstable_by(cmp_ranked_desc);
        partial.sort_unstable_by(cmp_ranked_desc);
        assert_eq!(partial.len(), reference.len());
        // Only the first 62 ranks are guaranteed globally. The remaining rows
        // belong to the unfinished batch and must match the old trimming policy.
        for (row, best) in partial[..62].iter().zip(&all) {
            assert_eq!(row.hand_uid, best.hand_uid);
        }
        for (row, best) in partial.iter().zip(&reference) {
            assert_eq!(row.hand_uid, best.hand_uid);
        }
    }

    #[test]
    fn report_state_is_small_and_concurrent_deep_rayon_never_overflows_stack() {
        use std::sync::Arc;
        assert!(
            std::mem::size_of::<ReportState>() <= 1024,
            "ReportState must remain compact on the stack, got {} B",
            std::mem::size_of::<ReportState>()
        );
        assert_eq!(
            std::mem::size_of::<Box<ReportState>>(),
            std::mem::size_of::<usize>()
        );

        let pool = Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .stack_size(2 * 1024 * 1024)
                .build()
                .unwrap(),
        );

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let pool_cl = Arc::clone(&pool);
                std::thread::Builder::new()
                    .stack_size(2 * 1024 * 1024)
                    .spawn(move || {
                        let res = pool_cl.install(|| {
                            (0u64..6_000)
                                .into_par_iter()
                                .try_fold(
                                    || (ReportState::new_boxed(6, 5, false), Vec::<EventV2Rec>::new()),
                                    |(mut st, mut ev_buf), idx| -> Result<_> {
                                        ev_buf.clear();
                                        st.scanned += 1;
                                        st.matched += 1;
                                        st.summary.hands += 1;
                                        st.summary.net_bb_sum += (idx % 7) as f64;
                                        st.by_pos[(idx % 9) as usize].hands += 1;
                                        st.by_stack[(idx % 6) as usize].hands += 1;
                                        st.by_pot[(idx % 5) as usize].hands += 1;
                                        st.by_pot_type[(idx % 9) as usize].hands += 1;
                                        st.by_stas[(idx % 6) as usize].hands += 1;
                                        Ok((st, ev_buf))
                                    },
                                )
                                .map(|r| r.map(|(st, _)| st))
                                .try_reduce(
                                    || ReportState::new_boxed(6, 5, false),
                                    |mut a, b| {
                                        a.merge(b, 0, 0);
                                        Ok(a)
                                    },
                                )
                        })
                        .unwrap();
                        assert_eq!(res.scanned, 6_000);
                        assert_eq!(res.matched, 6_000);
                        assert_eq!(res.summary.hands, 6_000);
                    })
                    .unwrap()
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn compute_pot_report_cancellable_stops_immediately() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pd_pots_cancel_test_{}_{nanos}",
            std::process::id()
        ));
        let db = Database::open_or_create(&dir).unwrap();
        let subj = Subject::AllPlayers;
        let spec = PotReportSpec::default();
        let res = compute_pot_report_with_index_cancellable(&db, &subj, "All", &spec, None, || true);
        assert!(matches!(res, Err(crate::error::StatsError::Cancelled)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ev_bb_sort_orders_by_ev_bb_distinct_from_ev_diff() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pd_ev_bb_sort_{}_{nanos}", std::process::id()));
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb: Units = 20_000;

        let mk_hand = |hid: &str, ts: i64, hero_net_bb: i64, hero_ev_bb: i64| {
            let mut bs = BoardSet::EMPTY;
            bs.set_board(
                0,
                &[
                    Card::parse("As").unwrap(),
                    Card::parse("7d").unwrap(),
                    Card::parse("2c").unwrap(),
                    Card::parse("9h").unwrap(),
                    Card::parse("4c").unwrap(),
                ],
            );
            let pot_half = hero_net_bb.unsigned_abs() as i64;
            let winner_seat = if hero_net_bb >= 0 { 2 } else { 1 };
            let events = vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::Raise,
                    amount: pot_half * bb,
                    is_raise_to: true,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 2,
                    street: Street::Preflop,
                    action: ActionKind::Call,
                    amount: (pot_half - 1) * bb,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(winner_seat, Street::Showdown, ActionKind::Collect, 2 * pot_half * bb),
            ];
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: hid.to_string(),
                tournament_id: None,
                table_name: "NL200".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 2,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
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
                buyin_currency: pd_model::Currency::Chips,
                buyin_known: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Villain".into(),
                        starting_stack: pot_half * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Kd Qc"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Hero".into(),
                        starting_stack: pot_half * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Kh"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ],
                events,
                boards: bs,
                raw_text: format!("Hand #{hid}"),
            };
            let mut ch = canonicalize_and_verify(raw, 1, 1).expect("hand must verify");
            for p in &mut ch.players {
                if p.rec.seat_no == 2 {
                    p.rec.ev_net_units = hero_ev_bb * bb;
                } else {
                    p.rec.ev_net_units = -hero_ev_bb * bb;
                }
            }
            ch
        };

        // Hand 1: lost -100 bb, EV = +20 bb  => ev_diff = -120 bb
        // Hand 2: won  +10 bb, EV =  +7 bb  => ev_diff =  +3 bb
        // Hand 3: won +100 bb, EV = -60 bb  => ev_diff = +160 bb
        let hands = vec![
            mk_hand("ev1", 1_700_000_100, -100, 20),
            mk_hand("ev2", 1_700_000_200, 10, 7),
            mk_hand("ev3", 1_700_000_300, 100, -60),
        ];
        db.ingest_hands("ev_sort_test", hands, vec![]).unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let subj = Subject::player(hero_id);
        let spec = PotReportSpec::default();
        let (_, opt_idx) = compute_pot_report_with_index(&db, &subj, "Hero", &spec, None).unwrap();
        let idx = opt_idx.expect("cached index");

        let ev_desc_u = query_pot_report_hands(&db, &subj, &spec, None, PotHandsSort::EvBbDesc, 0, 10).unwrap();
        let ev_desc_c = query_cached_pot_hands(&db, &idx, None, PotHandsSort::EvBbDesc, 0, 10).unwrap();
        let ev_desc_vals: Vec<f64> = ev_desc_u.items.iter().map(|h| h.ev_bb).collect();
        assert_eq!(ev_desc_vals, vec![20.0, 7.0, -60.0]);
        assert_eq!(
            ev_desc_c.items.iter().map(|h| h.ev_bb).collect::<Vec<_>>(),
            ev_desc_vals
        );

        let ev_asc_u = query_pot_report_hands(&db, &subj, &spec, None, PotHandsSort::EvBbAsc, 0, 10).unwrap();
        let ev_asc_c = query_cached_pot_hands(&db, &idx, None, PotHandsSort::EvBbAsc, 0, 10).unwrap();
        let ev_asc_vals: Vec<f64> = ev_asc_u.items.iter().map(|h| h.ev_bb).collect();
        assert_eq!(ev_asc_vals, vec![-60.0, 7.0, 20.0]);
        assert_eq!(
            ev_asc_c.items.iter().map(|h| h.ev_bb).collect::<Vec<_>>(),
            ev_asc_vals
        );

        // EvDiffDesc sorts by (net_bb - ev_bb): [+160, +3, -120], which gives the opposite ev_bb order!
        let diff_desc_u = query_pot_report_hands(&db, &subj, &spec, None, PotHandsSort::EvDiffDesc, 0, 10).unwrap();
        let diff_desc_vals: Vec<f64> = diff_desc_u.items.iter().map(|h| h.ev_bb).collect();
        assert_eq!(diff_desc_vals, vec![-60.0, 7.0, 20.0]);
        assert_ne!(ev_desc_vals, diff_desc_vals);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5050_pot_report_hand_strength_and_spot_stat_spec() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pd_pot_v5050_{}_{nanos}", std::process::id()));
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb: Units = 10_000;

        let parse_cards = |s: &str| -> Vec<Card> {
            s.split_whitespace()
                .map(|t| Card::parse(t).expect("valid card"))
                .collect()
        };
        let raise_to = |seat: u8, street: Street, to_amt: Units| RawEvent {
            actor_seat: seat,
            street,
            action: ActionKind::Raise,
            amount: to_amt,
            is_raise_to: true,
            is_allin_marked: false,
            board_idx: 0,
            time_ms: 0,
            synthesized: false,
        };

        // Hand 1 (1001): Hero BTN opens, BB 3-bets, Hero calls -> flop As Kh 7d -> turn 2c -> river Qd -> Hero AhQh makes Top Two Pair (`two_pair`, slot 13).
        let mut h1_bs = BoardSet::EMPTY;
        h1_bs.set_board(0, &parse_cards("As Kh 7d 2c Qd"));
        let h1 = canonicalize_and_verify(
            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: "1001".to_string(),
                tournament_id: None,
                table_name: "T1".to_string(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_700_100_100,
                sb_units: 5_000,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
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
                buyin_currency: pd_model::Currency::Chips,
                buyin_known: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Qh"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Villain".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Jd Td"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    raise_to(1, Street::Preflop, 3 * bb),
                    raise_to(2, Street::Preflop, 10 * bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Call, 7 * bb),
                    RawEvent::simple(2, Street::Flop, ActionKind::Bet, 10 * bb),
                    RawEvent::simple(1, Street::Flop, ActionKind::Call, 10 * bb),
                    RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 40 * bb),
                ],
                boards: h1_bs,
                raw_text: "Hand #1001".to_string(),
            },
            1,
            1,
        )
        .expect("hand 1001 must verify");

        // Hand 2 (1002): 3-way flop where Hero opens & folds on Flop (`hero_folded_street == 1`) while V1 & V2 see Turn/River.
        let mut h2_bs = BoardSet::EMPTY;
        h2_bs.set_board(0, &parse_cards("9s 9h 2d Tc Ts"));
        let h2 = canonicalize_and_verify(
            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: "1002".to_string(),
                tournament_id: None,
                table_name: "T1".to_string(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_700_100_200,
                sb_units: 5_000,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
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
                buyin_currency: pd_model::Currency::Chips,
                buyin_known: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Qs Jh"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "V1".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Kc Qd"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 3,
                        player_name: "V2".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("As Ad"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                    raise_to(1, Street::Preflop, 3 * bb),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 25_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::Flop, ActionKind::Bet, 3 * bb),
                    RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Flop, ActionKind::Call, 3 * bb),
                    RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 15 * bb),
                ],
                boards: h2_bs,
                raw_text: "Hand #1002".to_string(),
            },
            1,
            1,
        )
        .expect("hand 1002 must verify");

        // Hand 3 (1003): Preflop fold (never saw flop).
        let h3 = canonicalize_and_verify(
            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: "1003".to_string(),
                tournament_id: None,
                table_name: "T1".to_string(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_700_100_300,
                sb_units: 5_000,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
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
                buyin_currency: pd_model::Currency::Chips,
                buyin_known: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("7c 2s"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Villain".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens(""),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb),
                ],
                boards: BoardSet::EMPTY,
                raw_text: "Hand #1003".to_string(),
            },
            1,
            1,
        )
        .expect("hand 1003 must verify");

        db.ingest_hands("v5050_pot", vec![h1, h2, h3], vec![]).unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let subj = Subject::player(hero_id);

        // 1. HandStrengthStreet::Last should classify all 3 hands (sum == 3):
        //    - #1001 saw river (AhQh on As Kh 7d 2c Kc -> Two Pair Aces & Kings)
        //    - #1002 folded on flop (QsJh on 9s 9h 2d -> Air + 2 Overcards, NOT turn/river Two Pair!)
        //    - #1003 folded pf -> no_strength_data
        let spec_last = PotReportSpec::default();
        let (res_last, idx_opt) =
            compute_pot_report_with_index(&db, &subj, "Hero", &spec_last, None).unwrap();
        let idx = idx_opt.unwrap();
        let total_hs_hands: u64 = res_last.by_hand_strength.iter().map(|r| r.hands).sum();
        assert_eq!(total_hs_hands, 3, "by_hand_strength must account for 100% of matched hands");
        assert!(res_last.by_hand_strength.iter().any(|r| r.key == "two_pair" && r.hands == 1));
        assert!(res_last.by_hand_strength.iter().any(|r| r.key == "air_2_over" && r.hands == 1));
        assert!(res_last.by_hand_strength.iter().any(|r| r.key == "no_strength_data" && r.hands == 1));

        // Cached drilldown == Streaming uncached drilldown on HandStrength::slot = Some(13) (Two Pair)
        let d_tp = PotBucketDrill::HandStrength {
            slot: Some(13),
            street: HandStrengthStreet::Last,
        };
        let p_tp_c = query_cached_pot_hands(&db, &idx, Some(&d_tp), PotHandsSort::DateAsc, 0, 10).unwrap();
        let p_tp_u = query_pot_report_hands(&db, &subj, &spec_last, Some(&d_tp), PotHandsSort::DateAsc, 0, 10).unwrap();
        assert_eq!(p_tp_c.total_count, 1);
        assert_eq!(p_tp_u.total_count, 1);
        assert_eq!(p_tp_c.items[0].hand_uid, p_tp_u.items[0].hand_uid);

        // HandStrengthStreet::Flop puts #1001 in TopPairStrong (11), #1002 in AirTwoOver (2), #1003 in no_strength_data
        let spec_flop = PotReportSpec {
            hand_strength_street: HandStrengthStreet::Flop,
            ..PotReportSpec::default()
        };
        let (res_flop, _) =
            compute_pot_report_with_index(&db, &subj, "Hero", &spec_flop, None).unwrap();
        assert!(res_flop.by_hand_strength.iter().any(|r| r.key == "top_pair_strong" && r.hands == 1));
        assert!(res_flop.by_hand_strength.iter().any(|r| r.key == "air_2_over" && r.hands == 1));

        // HandStrengthStreet::River sees ONLY #1001 on river (#1002 folded on flop -> no_strength_data!)
        let spec_river = PotReportSpec {
            hand_strength_street: HandStrengthStreet::River,
            ..PotReportSpec::default()
        };
        let (res_river, _) =
            compute_pot_report_with_index(&db, &subj, "Hero", &spec_river, None).unwrap();
        assert_eq!(res_river.by_hand_strength.iter().find(|r| r.key == "no_strength_data").map(|r| r.hands), Some(2));

        // 2. spot_stat_spec:
        //    (a) Hero Open -> faced 3-bet -> Call (`act` matches #1001)
        let spot_call3b: crate::custom_spec::PlainBuilderSpec = serde_json::from_value(serde_json::json!({
            "id": "spot_open_call_3b",
            "description": "Опен -> колл 3-бета",
            "scope": "Preflop",
            "line_dsl": "pre:H.r -> pre:O1.r",
            "line_anchor": "Suffix",
            "action_kinds": ["call"]
        }))
        .unwrap();
        let spec_spot = PotReportSpec {
            spot_stat_spec: Some(spot_call3b),
            spot_stat_match: Some("act".to_string()),
            ..PotReportSpec::default()
        };
        let (res_spot, idx_spot) =
            compute_pot_report_with_index(&db, &subj, "Hero", &spec_spot, None).unwrap();
        assert_eq!(res_spot.matched_hands, 1, "only #1001 matches open->call 3bet");
        assert_eq!(idx_spot.unwrap().hands.len(), 1);
        let q_spot = query_pot_report_hands(&db, &subj, &spec_spot, None, PotHandsSort::DateDesc, 0, 10).unwrap();
        assert_eq!(q_spot.total_count, 1);

        //    (b) `spot_stat_match: "act"` vs `"opp"` on unopened RFI raise (`#1001` & `#1002` raised, `#1003` only had opp and folded!)
        let spot_rfi: crate::custom_spec::PlainBuilderSpec = serde_json::from_value(serde_json::json!({
            "id": "spot_rfi_chk",
            "scope": "Preflop",
            "unopened": true,
            "raise_available": true,
            "action_kinds": ["raise"]
        }))
        .unwrap();
        let (rfi_act, _) = compute_pot_report_with_index(
            &db,
            &subj,
            "Hero",
            &PotReportSpec {
                spot_stat_spec: Some(spot_rfi.clone()),
                spot_stat_match: Some("act".to_string()),
                ..PotReportSpec::default()
            },
            None,
        )
        .unwrap();
        let (rfi_opp, _) = compute_pot_report_with_index(
            &db,
            &subj,
            "Hero",
            &PotReportSpec {
                spot_stat_spec: Some(spot_rfi),
                spot_stat_match: Some("opp".to_string()),
                ..PotReportSpec::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(rfi_act.matched_hands, 2, "RFI act matches #1001 and #1002");
        assert_eq!(rfi_opp.matched_hands, 3, "RFI opp also includes #1003 fold");

        //    (c) Invalid spot_stat_spec (missing scope) returns explicit Err
        let bad_ps: crate::custom_spec::PlainBuilderSpec = serde_json::from_value(serde_json::json!({
            "positions": ["BTN"],
            "action_kinds": ["raise"]
        }))
        .unwrap();
        let bad_res = compute_pot_report_with_index(
            &db,
            &subj,
            "Hero",
            &PotReportSpec {
                spot_stat_spec: Some(bad_ps),
                ..PotReportSpec::default()
            },
            None,
        );
        assert!(bad_res.is_err(), "invalid spot_stat_spec must fail loudly");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5065_usd_buyin_filter_unknown_separation_and_tournament_drill() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pd_v5065_buyin_{}_{nanos}", std::process::id()));
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb: Units = 10_000;
        let sb: Units = 5_000;
        let mk = |hid: &str,
                  tid: Option<&str>,
                  ts: i64,
                  fmt: GameFormat,
                  bi: i32,
                  cur: Currency,
                  known: bool,
                  bb_u: Units| {
            let raw = RawParsedHand {
                room: Room::GGPoker,
                room_hand_id: hid.to_string(),
                tournament_id: tid.map(|s| s.to_string()),
                table_name: "T1".to_string(),
                game_type: GameType::Nlh,
                format: fmt,
                currency: Currency::Chips,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb_u / 2,
                bb_units: bb_u,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: bi,
                bounty_pool_cents: 0,
                buyin_currency: cur,
                buyin_known: known,
                tournament_level: 1,
                rake_units: 0,
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: Some(bb_u + bb_u / 2),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: 50 * bb_u,
                        bounty: 0,
                        is_hero: true,
                        is_sitting_out: false,
                        hole_cards: HoleCards::parse_tokens("As Kd"),
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Villain".into(),
                        starting_stack: 50 * bb_u,
                        bounty: 0,
                        is_hero: false,
                        is_sitting_out: false,
                        hole_cards: HoleCards::EMPTY,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb_u / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb_u),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb_u / 2),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb_u),
                ],
                boards: BoardSet::EMPTY,
                raw_text: format!("Poker Hand #{hid}"),
            };
            canonicalize_and_verify(raw, 1, 1).unwrap()
        };

        // 1) €20 EUR (~$21.60 USD) in same tournament with 4 hands to test late_hand_uid + chronological sort
        // 2) ¥108 CNY (~$15.00 USD)
        // 3) $0 Freeroll (known=true)
        // 4) Unknown buy-in (known=false)
        let hands = vec![
            mk("h1", Some("1001"), 1_700_000_100, GameFormat::Pko, 2000, Currency::Eur, true, bb),
            mk("h2", Some("1001"), 1_700_000_200, GameFormat::Pko, 2000, Currency::Eur, true, bb),
            mk("h3", Some("1001"), 1_700_000_300, GameFormat::Pko, 2000, Currency::Eur, true, bb * 2),
            mk("h4", Some("1001"), 1_700_000_400, GameFormat::Pko, 2000, Currency::Eur, true, bb * 2),
            mk("h5", Some("1002"), 1_700_000_500, GameFormat::Mtt, 10800, Currency::Cny, true, sb * 2),
            mk("h6", Some("1003"), 1_700_000_600, GameFormat::Flipout, 0, Currency::Usd, true, bb),
            mk("h7", Some("1004"), 1_700_000_700, GameFormat::Satellite, 0, Currency::Chips, false, bb),
        ];
        db.ingest_hands("v5065_buyin.txt", hands, vec![]).unwrap();
        let hero_id = db.resolve_player_id(Room::GGPoker, "Hero").unwrap().unwrap();
        let subj = Subject::player(hero_id);

        // Filter $11-$33 USD -> matches ONLY €20 ($21.60) and ¥108 ($15.00) = 5 hands (NOT freeroll $0, NOT unknown!)
        let (rep_mid, _) = compute_pot_report_with_index(
            &db,
            &subj,
            "Hero",
            &PotReportSpec {
                filter: QueryFilter::new().with_buyin_range(Some(1100), Some(3300)),
                ..PotReportSpec::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(rep_mid.matched_hands, 5);
        let mtt = rep_mid.mtt_entries.as_ref().expect("mtt summary present");
        assert_eq!(mtt.tournaments.len(), 2);
        let t1001 = mtt.tournaments.iter().find(|t| t.hands == 4).expect("t1001 row");
        assert_eq!(t1001.buyin_currency, "EUR");
        assert_eq!(t1001.buyin_cents, 2000);
        assert_eq!(t1001.buyin_usd_cents, 2160);
        assert!(t1001.late_hand_uid >= t1001.first_hand_uid && t1001.late_hand_uid <= t1001.last_hand_uid);

        // Filter Freerolls ($0..$0) -> matches ONLY Flipout #1003 (1 hand, NOT unknown Satellite!)
        let (rep_free, _) = compute_pot_report_with_index(
            &db,
            &subj,
            "Hero",
            &PotReportSpec {
                filter: QueryFilter::new().with_buyin_range(Some(0), Some(0)),
                ..PotReportSpec::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(rep_free.matched_hands, 1);
        assert_eq!(rep_free.top_lost.first().unwrap().game_format, GameFormat::Flipout as u8);

        // Filter Unknown -> matches ONLY Satellite #1004 (1 hand, NOT freeroll!)
        let (rep_unk, _) = compute_pot_report_with_index(
            &db,
            &subj,
            "Hero",
            &PotReportSpec {
                filter: QueryFilter::new().with_only_unknown_buyin(true),
                ..PotReportSpec::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(rep_unk.matched_hands, 1);

        // collect_tournament_hands -> returns chronological ascending hands for t1001
        let th_u64: u64 = t1001.tournament_hash.parse().unwrap();
        let seq = collect_tournament_hands(&db, &subj, t1001.room_id, th_u64, 500).unwrap();
        assert_eq!(seq.len(), 4);
        assert!(seq.windows(2).all(|w| w[0].timestamp_utc <= w[1].timestamp_utc));
        assert_eq!(seq[0].hand_uid, t1001.first_hand_uid);
        assert_eq!(seq[3].hand_uid, t1001.last_hand_uid);
        assert!(seq.iter().any(|h| h.hand_uid == t1001.late_hand_uid));

        // Regression: 6-hand tournament with blinds growing < 2x (bb -> 1.5*bb) must NOT collapse late_hand_uid to first_hand_uid
        let bb_slow = 100 * bb;
        let slow_hands = vec![
            mk("s1", Some("1005"), 1_700_001_000, GameFormat::Mtt, 1100, Currency::Usd, true, bb_slow),
            mk("s2", Some("1005"), 1_700_001_100, GameFormat::Mtt, 1100, Currency::Usd, true, bb_slow),
            mk("s3", Some("1005"), 1_700_001_200, GameFormat::Mtt, 1100, Currency::Usd, true, bb_slow),
            mk("s4", Some("1005"), 1_700_001_300, GameFormat::Mtt, 1100, Currency::Usd, true, (bb_slow * 3) / 2),
            mk("s5", Some("1005"), 1_700_001_400, GameFormat::Mtt, 1100, Currency::Usd, true, (bb_slow * 3) / 2),
            mk("s6", Some("1005"), 1_700_001_500, GameFormat::Mtt, 1100, Currency::Usd, true, (bb_slow * 3) / 2),
        ];
        db.ingest_hands("slow_blinds.txt", slow_hands, vec![]).unwrap();
        let (rep_slow, _) = compute_pot_report_with_index(
            &db,
            &subj,
            "Hero",
            &PotReportSpec {
                filter: QueryFilter::new().with_buyin_range(Some(1000), Some(1200)),
                ..PotReportSpec::default()
            },
            None,
        )
        .unwrap();
        let t1005 = rep_slow
            .mtt_entries
            .as_ref()
            .expect("mtt summary for slow blinds")
            .tournaments
            .iter()
            .find(|t| t.hands == 6)
            .expect("t1005 slow blinds row");
        assert_ne!(t1005.late_hand_uid, t1005.first_hand_uid, "late_hand_uid must advance past hand 0 when blinds grow <2x");

        // Regression v5.0.80: late-reg jump where blinds double on hand 4 of 100 must NOT pull late_hand_uid back to hand 4;
        // <= 400 hands uses last 25% (idx = 75 for 100 hands, idx = 30 for 40 hands), > 400 hands uses last 100 hands (idx = 500 for 600 hands).
        let mut late100 = Vec::with_capacity(100);
        for i in 0..100u32 {
            let hbb = if i < 4 { bb_slow } else { bb_slow * 2 };
            late100.push(mk(
                &format!("lr_{i}"),
                Some("1006"),
                1_700_010_000 + i64::from(i) * 60,
                GameFormat::Mtt,
                1100,
                Currency::Usd,
                true,
                hbb,
            ));
        }
        let mut short40 = Vec::with_capacity(40);
        for i in 0..40u32 {
            short40.push(mk(
                &format!("sh_{i}"),
                Some("1007"),
                1_700_020_000 + i64::from(i) * 60,
                GameFormat::Mtt,
                1100,
                Currency::Usd,
                true,
                bb_slow,
            ));
        }
        let mut deep600 = Vec::with_capacity(600);
        for i in 0..600u32 {
            let hbb = if i < 10 { bb_slow } else { bb_slow * 4 };
            deep600.push(mk(
                &format!("dp_{i}"),
                Some("1008"),
                1_700_030_000 + i64::from(i) * 60,
                GameFormat::Mtt,
                1100,
                Currency::Usd,
                true,
                hbb,
            ));
        }
        db.ingest_hands("v5080_late100.txt", late100, vec![]).unwrap();
        db.ingest_hands("v5080_short40.txt", short40, vec![]).unwrap();
        db.ingest_hands("v5080_deep600.txt", deep600, vec![]).unwrap();
        let (rep_late, _) = compute_pot_report_with_index(
            &db,
            &subj,
            "Hero",
            &PotReportSpec {
                filter: QueryFilter::new().with_buyin_range(Some(1000), Some(1200)),
                ..PotReportSpec::default()
            },
            None,
        )
        .unwrap();
        let ts_late = &rep_late.mtt_entries.as_ref().unwrap().tournaments;
        let check_idx = |hands_cnt: u64, expected_idx: usize| {
            let row = ts_late.iter().find(|t| t.hands == hands_cnt).unwrap();
            let seq = collect_tournament_hands(&db, &subj, row.room_id, row.tournament_hash.parse().unwrap(), 2000).unwrap();
            assert_eq!(seq.len(), hands_cnt as usize);
            assert_eq!(row.late_hand_uid, seq[expected_idx].hand_uid, "hands={hands_cnt}");
        };
        check_idx(100, 75);
        check_idx(40, 30);
        check_idx(600, 500);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5069_alias_per_player_tournaments_first_ts_sort_and_player_isolation() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pd_v5069_mtt_{}_{nanos}", std::process::id()));
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb: Units = 10_000;
        let mk_player = |hid: &str, tid: &str, ts: i64, hero_name: &str| {
            let raw = RawParsedHand {
                room: Room::GGPoker,
                room_hand_id: hid.to_string(),
                tournament_id: Some(tid.to_string()),
                table_name: "T1".to_string(),
                game_type: GameType::Nlh,
                format: GameFormat::Pko,
                currency: Currency::Chips,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 2500,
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
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: hero_name.into(),
                        starting_stack: 50 * bb,
                        bounty: 0,
                        is_hero: true,
                        is_sitting_out: false,
                        hole_cards: HoleCards::parse_tokens("As Kd"),
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Villain".into(),
                        starting_stack: 50 * bb,
                        bounty: 0,
                        is_hero: false,
                        is_sitting_out: false,
                        hole_cards: HoleCards::EMPTY,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb),
                ],
                boards: BoardSet::EMPTY,
                raw_text: format!("Poker Hand #{hid}"),
            };
            canonicalize_and_verify(raw, 1, 1).unwrap()
        };

        // Shared tournament #9001: Alice & Bob both play, starting at ts=100 (Alice finishes late at ts=500)
        // Tournament #9002: Alice only, starts LATER at ts=200 and finishes earlier at ts=250.
        // Expected default order: #9002 (first_ts=200) BEFORE #9001 rows (first_ts=100)!
        let hands = vec![
            mk_player("a1", "9001", 1_700_000_100, "Alice"),
            mk_player("a2", "9001", 1_700_000_500, "Alice"),
            mk_player("b1", "9001", 1_700_000_120, "Bob"),
            mk_player("a3", "9002", 1_700_000_200, "Alice"),
            mk_player("a4", "9002", 1_700_000_250, "Alice"),
        ];
        db.ingest_hands("v5069_alias_mtt.txt", hands, vec![]).unwrap();
        let alice_id = db.resolve_player_id(Room::GGPoker, "Alice").unwrap().unwrap();
        let bob_id = db.resolve_player_id(Room::GGPoker, "Bob").unwrap().unwrap();
        let school_alias = Subject::alias(
            "SchoolAlias",
            vec![AliasMember::unbounded(alice_id), AliasMember::unbounded(bob_id)],
        );

        let (rep, _) = compute_pot_report_with_index(&db, &school_alias, "SchoolAlias", &PotReportSpec::default(), None).unwrap();
        let mtt = rep.mtt_entries.as_ref().expect("mtt entries present");
        assert_eq!(mtt.tournaments.len(), 3, "expected 1 row per (player, tournament): Alice #9002, Alice #9001, Bob #9001");
        assert!(
            mtt.tournaments.windows(2).all(|w| w[0].first_ts >= w[1].first_ts),
            "tournaments must be sorted descending by first_ts matching displayed start date"
        );
        assert_eq!(mtt.tournaments[0].player_name, "Alice");
        assert_eq!(mtt.tournaments[0].hands, 2);
        let shared_alice = mtt
            .tournaments
            .iter()
            .find(|t| t.player_id == alice_id && t.hands == 2 && t.first_ts == 1_700_000_100)
            .expect("Alice row in shared #9001");
        let shared_bob = mtt
            .tournaments
            .iter()
            .find(|t| t.player_id == bob_id && t.hands == 1 && t.first_ts == 1_700_000_120)
            .expect("Bob row in shared #9001");
        assert_eq!(shared_alice.player_name, "Alice");
        assert_eq!(shared_bob.player_name, "Bob");

        // Player-isolated hand collection for shared #9001 must return only Bob's hand when queried for Bob
        let th_shared: u64 = shared_bob.tournament_hash.parse().unwrap();
        let bob_hands = collect_tournament_hands(&db, &Subject::player(bob_id), shared_bob.room_id, th_shared, 500).unwrap();
        assert_eq!(bob_hands.len(), 1);
        let alice_hands = collect_tournament_hands(&db, &Subject::player(alice_id), shared_alice.room_id, th_shared, 500).unwrap();
        assert_eq!(alice_hands.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5071_stage_x_bb_and_level_filters_with_late_reg_and_hands_parity() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pd_v5071_stage_{}_{nanos}", std::process::id()));
        let mut db = Database::open_or_create(&dir).unwrap();
        let unit: Units = 10_000;

        let mk_tourney_3max = |hid: &str,
                               room: Room,
                               tid: &str,
                               ts: i64,
                               lvl: i16,
                               bb_chips: i64,
                               s_hero: i64,
                               s_v1: i64,
                               s_v2: i64| {
            let bb_u = bb_chips * unit;
            let h_u = s_hero * unit;
            let v1_u = s_v1 * unit;
            let v2_u = s_v2 * unit;
            let raw = RawParsedHand {
                room,
                room_hand_id: hid.to_string(),
                tournament_id: Some(tid.to_string()),
                table_name: format!("T-{tid}"),
                game_type: GameType::Nlh,
                format: GameFormat::Mtt,
                currency: Currency::Chips,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb_u / 2,
                bb_units: bb_u,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 2200,
                bounty_pool_cents: 0,
                buyin_currency: Currency::Usd,
                buyin_known: true,
                tournament_level: lvl,
                rake_units: 0,
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: Some(bb_u + bb_u / 2),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: h_u,
                        bounty: 0,
                        is_hero: true,
                        is_sitting_out: false,
                        hole_cards: HoleCards::parse_tokens("As Kd"),
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Opp1".into(),
                        starting_stack: v1_u,
                        bounty: 0,
                        is_hero: false,
                        is_sitting_out: false,
                        hole_cards: HoleCards::EMPTY,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 3,
                        player_name: "Opp2".into(),
                        starting_stack: v2_u,
                        bounty: 0,
                        is_hero: false,
                        is_sitting_out: false,
                        hole_cards: HoleCards::EMPTY,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb_u / 2),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb_u),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, bb_u / 2),
                    RawEvent::simple(3, Street::Showdown, ActionKind::Collect, bb_u),
                ],
                boards: BoardSet::EMPTY,
                raw_text: format!("Poker Hand #{hid}"),
            };
            canonicalize_and_verify(raw, 1, 1).unwrap()
        };

        // Also ingest a Cash hand (format=Cash, tournament_level=0) that must be excluded by both stage_x and level filters.
        let cash_raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "c1".to_string(),
            tournament_id: None,
            table_name: "Cash1".to_string(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_700_004_000,
            sb_units: unit / 2,
            bb_units: unit,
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
            total_pot_reported: Some(unit + unit / 2),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Hero".into(),
                    starting_stack: 100 * unit,
                    bounty: 0,
                    is_hero: true,
                    is_sitting_out: false,
                    hole_cards: HoleCards::parse_tokens("Ah Qh"),
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "CashOpp".into(),
                    starting_stack: 100 * unit,
                    bounty: 0,
                    is_hero: false,
                    is_sitting_out: false,
                    hole_cards: HoleCards::EMPTY,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, unit / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, unit),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, unit / 2),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, unit),
            ],
            boards: BoardSet::EMPTY,
            raw_text: "Poker Hand #c1".to_string(),
        };

        let hands = vec![
            // #9501: S0=5_000 -> 1.0x (lvl 1, bb=100), 3.5x (lvl 12, bb=1000), 12.0x (lvl 25, bb=4000)
            mk_tourney_3max("h1", Room::PokerStars, "9501", 1_700_001_000, 1, 100, 5_000, 5_000, 5_000),
            mk_tourney_3max("h2", Room::PokerStars, "9501", 1_700_002_000, 12, 1_000, 15_000, 20_000, 17_500),
            mk_tourney_3max("h3", Room::PokerStars, "9501", 1_700_003_000, 25, 4_000, 60_000, 70_000, 50_000),
            // #9502: Late reg -> Hero S0=5_000, table avg=17_500 -> 3.5x on Hero's VERY FIRST hand (lvl 10, bb=800)
            mk_tourney_3max("h4", Room::PokerStars, "9502", 1_700_002_500, 10, 800, 5_000, 25_000, 22_500),
            // #9503: iPoker-style tournament_level=0, S0=10_000 -> 1.0x then 4.0x (bb=500)
            mk_tourney_3max("h5", Room::PokerStars, "9503", 1_700_001_500, 0, 500, 10_000, 10_000, 10_000),
            mk_tourney_3max("h6", Room::PokerStars, "9503", 1_700_002_800, 0, 500, 40_000, 40_000, 40_000),
            canonicalize_and_verify(cash_raw, 1, 1).unwrap(),
        ];
        db.ingest_hands("v5071_stage.txt", hands, vec![]).unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let subj = Subject::player(hero_id);

        // 1) Stage multiplier [2.0, 5.0] -> matches h2 (3.5x), late-reg h4 (3.5x), iPoker h6 (4.0x) = 3 hands!
        let spec_stage_mid = PotReportSpec {
            min_stage_x: Some(2.0),
            max_stage_x: Some(5.0),
            ..PotReportSpec::default()
        };
        let (rep_mid, _) =
            compute_pot_report_with_index(&db, &subj, "Hero", &spec_stage_mid, None).unwrap();
        assert_eq!(rep_mid.matched_hands, 3, "stage 2..5x must match h2, late-reg h4, iPoker h6");
        let page_mid = query_pot_report_hands(&db, &subj, &spec_stage_mid, None, PotHandsSort::DateDesc, 0, 20).unwrap();
        assert_eq!(page_mid.total_count, 3);
        let (uids_mid, uid_total) = query_pot_report_hand_uids_cancellable(
            &db,
            &subj,
            &spec_stage_mid,
            None,
            PotHandsSort::DateDesc,
            20,
            false,
            &|| false,
        )
        .unwrap();
        assert_eq!(uid_total, 3);
        assert_eq!(uids_mid.len(), 3);

        // 2) Date filter starting AFTER h1 (ts=1_700_001_900) still resolves S0=5_000 for #9501 via lookback!
        let spec_window_mid = PotReportSpec {
            filter: QueryFilter::new()
                .with_timestamp_range(Some(1_700_001_900), Some(1_700_002_100)),
            min_stage_x: Some(3.0),
            max_stage_x: Some(4.0),
            ..PotReportSpec::default()
        };
        let (rep_win, _) =
            compute_pot_report_with_index(&db, &subj, "Hero", &spec_window_mid, None).unwrap();
        assert_eq!(rep_win.matched_hands, 1, "date-windowed query must still find S0=5000 via lookback for h2 (3.5x)");

        // 3) Tournament level [1..15] matches h1 (1), h2 (12), h4 (10) = 3 hands, EXCLUDING level==0 (h5, h6, Cash)!
        let spec_lvl = PotReportSpec {
            filter: QueryFilter::new().with_tournament_level_range(Some(1), Some(15)),
            ..PotReportSpec::default()
        };
        let (rep_lvl, _) =
            compute_pot_report_with_index(&db, &subj, "Hero", &spec_lvl, None).unwrap();
        assert_eq!(rep_lvl.matched_hands, 3, "level 1..15 must exclude level=0 and cash hands");
        let page_lvl = query_pot_report_hands(&db, &subj, &spec_lvl, None, PotHandsSort::DateDesc, 0, 20).unwrap();
        assert_eq!(page_lvl.total_count, 3);

        // 4) BB filter [800..1500] chips matches ONLY h2 (1000) and h4 (800) = 2 hands
        let spec_bb = PotReportSpec {
            filter: QueryFilter::new().with_bb_range(Some(800 * unit), Some(1_500 * unit)),
            ..PotReportSpec::default()
        };
        let (rep_bb, _) =
            compute_pot_report_with_index(&db, &subj, "Hero", &spec_bb, None).unwrap();
        assert_eq!(rep_bb.matched_hands, 2);

        // 5) AllPlayers with min_stage_x >= 10.0 matches ONLY h3 (12.0x) across its 3 seats = 3 records
        let spec_all_deep = PotReportSpec {
            min_stage_x: Some(10.0),
            ..PotReportSpec::default()
        };
        let (rep_all_deep, _) =
            compute_pot_report_with_index(&db, &Subject::AllPlayers, "All", &spec_all_deep, None).unwrap();
        assert_eq!(rep_all_deep.matched_hands, 3);
        let page_all_deep = query_pot_report_hands(&db, &Subject::AllPlayers, &spec_all_deep, None, PotHandsSort::DateDesc, 0, 20).unwrap();
        assert_eq!(page_all_deep.total_count, 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5091_large_cohort_streaming_parity_and_mtt_guard() {
        let dir = std::env::temp_dir().join(format!("pd_v5091_large_cohort_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb: Units = 10_000;
        let mk_player = |hid: &str, tid: &str, ts: i64, hero_name: &str| {
            let raw = RawParsedHand {
                room: Room::GGPoker,
                room_hand_id: hid.to_string(),
                tournament_id: Some(tid.to_string()),
                table_name: "T1".to_string(),
                game_type: GameType::Nlh,
                format: GameFormat::Pko,
                currency: Currency::Chips,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 2500,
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
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: hero_name.into(),
                        starting_stack: 50 * bb,
                        bounty: 0,
                        is_hero: true,
                        is_sitting_out: false,
                        hole_cards: HoleCards::parse_tokens("As Kd"),
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "VillainOut".into(),
                        starting_stack: 50 * bb,
                        bounty: 0,
                        is_hero: false,
                        is_sitting_out: false,
                        hole_cards: HoleCards::EMPTY,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb),
                ],
                boards: BoardSet::EMPTY,
                raw_text: format!("Poker Hand #{hid}"),
            };
            canonicalize_and_verify(raw, 1, 1).unwrap()
        };

        let hands = vec![
            mk_player("lc1", "9001", 1_700_000_100, "Alice"),
            mk_player("lc2", "9001", 1_700_000_200, "Alice"),
            mk_player("lc3", "9001", 1_700_000_300, "Bob"),
            mk_player("lc4", "9002", 1_700_000_400, "Bob"),
        ];
        db.ingest_hands("large_cohort.txt", hands, vec![]).unwrap();
        let alice_id = db.resolve_player_id(Room::GGPoker, "Alice").unwrap().unwrap();
        let bob_id = db.resolve_player_id(Room::GGPoker, "Bob").unwrap().unwrap();

        let small = Subject::Cohort {
            name: Some("Small".into()),
            player_ids: vec![alice_id, bob_id],
        };
        let mut big_ids = vec![alice_id, bob_id];
        big_ids.extend(9_000_001u64..=9_000_070u64);
        let large = Subject::Cohort {
            name: Some("Large72".into()),
            player_ids: big_ids,
        };

        let (rep_small, _) =
            compute_pot_report_with_index(&db, &small, "Small", &PotReportSpec::default(), None)
                .unwrap();
        let (rep_large, _) =
            compute_pot_report_with_index(&db, &large, "Large", &PotReportSpec::default(), None)
                .unwrap();
        assert_eq!(rep_small.matched_hands, 4);
        assert_eq!(rep_large.matched_hands, rep_small.matched_hands);
        assert!(rep_small.mtt_entries.is_some());
        assert!(
            rep_large.mtt_entries.is_none(),
            "large cohort (>64) must skip OOM-prone mtt_stubs aggregation"
        );
        assert!(compute_mtt_entries(&db, &large, &QueryFilter::default()).unwrap().is_none());

        let page_small = query_pot_report_hands(
            &db,
            &small,
            &PotReportSpec::default(),
            None,
            PotHandsSort::DateDesc,
            0,
            20,
        )
        .unwrap();
        let page_large = query_pot_report_hands(
            &db,
            &large,
            &PotReportSpec::default(),
            None,
            PotHandsSort::DateDesc,
            0,
            20,
        )
        .unwrap();
        assert_eq!(page_large.total_count, 4);
        assert_eq!(
            page_large.items.iter().map(|i| i.hand_uid).collect::<Vec<_>>(),
            page_small.items.iter().map(|i| i.hand_uid).collect::<Vec<_>>()
        );

        let stage_spec = PotReportSpec {
            min_stage_x: Some(0.5),
            max_stage_x: Some(2.0),
            ..PotReportSpec::default()
        };
        let (rep_stage_small, _) =
            compute_pot_report_with_index(&db, &small, "Small", &stage_spec, None).unwrap();
        let (rep_stage_large, _) =
            compute_pot_report_with_index(&db, &large, "Large", &stage_spec, None).unwrap();
        assert_eq!(rep_stage_large.matched_hands, rep_stage_small.matched_hands);

        let th_9001 = db.segments()[0].tournament_hash(0);
        let tourney_small =
            collect_tournament_hands(&db, &small, Room::GGPoker as u8, th_9001, 50).unwrap();
        let tourney_large =
            collect_tournament_hands(&db, &large, Room::GGPoker as u8, th_9001, 50).unwrap();
        assert_eq!(tourney_large.len(), 3);
        assert_eq!(
            tourney_large.iter().map(|i| i.hand_uid).collect::<Vec<_>>(),
            tourney_small.iter().map(|i| i.hand_uid).collect::<Vec<_>>()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5092_collect_tournament_hands_tail_mode() {
        let dir = std::env::temp_dir().join(format!(
            "pd_pot_tail_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 1_000 * pd_model::UNIT_SCALE;

        let mk = |hid: &str, ts: i64| {
            let raw = RawParsedHand {
                room: Room::GGPoker,
                room_hand_id: hid.to_string(),
                tournament_id: Some("99002".to_string()),
                table_name: "T_TAIL".to_string(),
                game_type: GameType::Nlh,
                format: GameFormat::Mtt,
                currency: Currency::Chips,
                table_max: 2,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 1000,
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
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "TailHero".into(),
                        starting_stack: 40 * bb,
                        bounty: 0,
                        is_hero: true,
                        is_sitting_out: false,
                        hole_cards: HoleCards::parse_tokens("As Ah"),
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "TailOpp".into(),
                        starting_stack: 40 * bb,
                        bounty: 0,
                        is_hero: false,
                        is_sitting_out: false,
                        hole_cards: HoleCards::EMPTY,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb),
                ],
                boards: BoardSet::EMPTY,
                raw_text: format!("Poker Hand #{hid}"),
            };
            canonicalize_and_verify(raw, 1, 1).unwrap()
        };

        let hands: Vec<_> = (1..=5)
            .map(|i| mk(&format!("tail_{i}"), 1_750_000_000 + i * 100))
            .collect();
        db.ingest_hands("tail.txt", hands, vec![]).unwrap();
        let pid = db.resolve_player_id(Room::GGPoker, "TailHero").unwrap().unwrap();
        let thash = db.segments()[0].tournament_hash(0);

        let head = collect_tournament_hands_with_tail(
            &db,
            &Subject::player(pid),
            Room::GGPoker as u8,
            thash,
            2,
            false,
        )
        .unwrap();
        let tail = collect_tournament_hands_with_tail(
            &db,
            &Subject::player(pid),
            Room::GGPoker as u8,
            thash,
            2,
            true,
        )
        .unwrap();

        assert_eq!(head.len(), 2);
        assert_eq!(
            head.iter().map(|h| h.timestamp_utc).collect::<Vec<_>>(),
            vec![1_750_000_100, 1_750_000_200]
        );
        assert_eq!(tail.len(), 2);
        assert_eq!(
            tail.iter().map(|h| h.timestamp_utc).collect::<Vec<_>>(),
            vec![1_750_000_400, 1_750_000_500]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws3_pot_meta_sidecar_shared_analysis_and_zero_event_ranking_parity() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pd_ws3_pot_parity_{}_{nanos}", std::process::id()));
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb: Units = 10_000;

        let parse_cards = |s: &str| -> Vec<Card> {
            s.split_whitespace()
                .map(|t| Card::parse(t).expect("valid card"))
                .collect()
        };
        let raise_to = |seat: u8, street: Street, to_amt: Units| RawEvent {
            actor_seat: seat,
            street,
            action: ActionKind::Raise,
            amount: to_amt,
            is_raise_to: true,
            is_allin_marked: false,
            board_idx: 0,
            time_ms: 0,
            synthesized: false,
        };

        // Segment 1: Cash 4-max with ante, flop fold, RIT flag, and BvB hand
        let mut bs1 = BoardSet::EMPTY;
        bs1.set_board(0, &parse_cards("As Kd 7c 2h 9s"));
        let h_cash_mw = canonicalize_and_verify(
            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: "ws3_1".into(),
                tournament_id: None,
                table_name: "CashT".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_760_000_100,
                sb_units: 5_000,
                bb_units: bb,
                ante_units: 1_000,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
                buyin_currency: Currency::Chips,
                buyin_known: false,
                tournament_level: 0,
                rake_units: 0,
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: None,
                is_rit: true,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Qh"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Vill1".into(),
                        starting_stack: 80 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ks Js"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 3,
                        player_name: "Vill2".into(),
                        starting_stack: 60 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("7d 6d"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 4,
                        player_name: "AnteFolder".into(),
                        starting_stack: 50 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("2c 3d"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: false,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostAnte, 1_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, 1_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostAnte, 1_000),
                    RawEvent::simple(4, Street::Preflop, ActionKind::PostAnte, 1_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                    raise_to(1, Street::Preflop, 3 * bb),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 25_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Bet, 4 * bb),
                    RawEvent::simple(2, Street::Flop, ActionKind::Call, 4 * bb),
                    RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 174_000),
                ],
                boards: bs1,
                raw_text: "WS3 Hand 1".into(),
            },
            1,
            1,
        )
        .expect("cash mw hand");

        // Segment 2: MTT preflop all-in + tournament lookup parity
        let mut bs2 = BoardSet::EMPTY;
        bs2.set_board(0, &parse_cards("Qc Jc 4d 8s 2h"));
        let h_mtt_ai = canonicalize_and_verify(
            RawParsedHand {
                room: Room::GGPoker,
                room_hand_id: "ws3_2".into(),
                tournament_id: Some("T99001".into()),
                table_name: "MttT".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Mtt,
                currency: Currency::Chips,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_760_000_200,
                sb_units: 5_000,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 1000,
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
                    RawSeat {
                        seat_no: 1,
                        player_name: "Hero".into(),
                        starting_stack: 15 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ac Kc"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "Vill1".into(),
                        starting_stack: 25 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Qd Qs"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::AllIn,
                        amount: 145_000,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    },
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 14 * bb),
                    RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 30 * bb),
                ],
                boards: bs2,
                raw_text: "WS3 Hand 2".into(),
            },
            1,
            2,
        )
        .expect("mtt ai hand");

        db.ingest_hands("seg1.txt", vec![h_cash_mw], vec![]).unwrap();
        db.ingest_hands("seg2.txt", vec![h_mtt_ai], vec![]).unwrap();

        // 1. Direct bit-exact field comparison: analyze_hand vs analyze_seat_from_shared vs pot_meta.bin
        let built = ensure_pot_meta_sidecars(&db);
        assert_eq!(built, 2, "must build pot_meta.bin for both segments");
        for seg in db.segments() {
            let meta = pot_meta_sidecar::load_pot_meta(seg).expect("pot_meta must load");
            assert!(meta.byte_len() > 48);
            let hands = seg.hands();
            let players = seg.read_all_player_hands_ephemeral().unwrap();
            for p in &players {
                let h_idx = p.hand_local_idx as usize;
                let hand = &hands[h_idx];
                let evs = seg.read_hand_events(hand).unwrap();
                let shared = analyze_hand_shared(hand, &evs);
                for basis in [PotReportStackBasis::Own, PotReportStackBasis::Effective] {
                    for allin_mode in [AllInMode::Strict, AllInMode::H2n15Bb] {
                        for hs in [
                            None,
                            Some(HandStrengthStreet::Last),
                            Some(HandStrengthStreet::Flop),
                            Some(HandStrengthStreet::Turn),
                            Some(HandStrengthStreet::River),
                        ] {
                            let ref_a = analyze_hand(hand, p, &evs, basis, allin_mode, hs);
                            let sh_a =
                                analyze_seat_from_shared(hand, p, &shared, &evs, basis, allin_mode, hs);
                            let pm_a = analyze_seat_from_pot_meta(hand, p, &meta, h_idx, basis, hs)
                                .expect("seat < 16 must hit pot_meta");
                            for (label, got) in [("shared", &sh_a), ("pot_meta", &pm_a)] {
                                assert_eq!(got.hand_uid, ref_a.hand_uid, "{label}");
                                assert_eq!(got.hero_pos_u8, ref_a.hero_pos_u8, "{label}");
                                assert_eq!(got.net_units, ref_a.net_units, "{label}");
                                assert_eq!(got.pot_units, ref_a.pot_units, "{label}");
                                assert_eq!(got.pot_type, ref_a.pot_type, "{label}");
                                assert_eq!(got.is_bvb, ref_a.is_bvb, "{label}");
                                assert_eq!(got.players_on_flop, ref_a.players_on_flop, "{label}");
                                assert_eq!(got.allin_preflop, ref_a.allin_preflop, "{label}");
                                assert_eq!(got.saw_flop, ref_a.saw_flop, "{label}");
                                assert_eq!(got.wwsf_won, ref_a.wwsf_won, "{label}");
                                assert_eq!(got.busted, ref_a.busted, "{label}");
                                assert_eq!(got.stas_mask, ref_a.stas_mask, "{label}");
                                assert_eq!(got.strength_slot, ref_a.strength_slot, "{label}");
                                assert_eq!(got.net_bb.to_bits(), ref_a.net_bb.to_bits(), "{label}");
                                assert_eq!(got.ev_bb.to_bits(), ref_a.ev_bb.to_bits(), "{label}");
                                assert_eq!(got.pot_bb.to_bits(), ref_a.pot_bb.to_bits(), "{label}");
                                assert_eq!(
                                    got.invested_bb.to_bits(),
                                    ref_a.invested_bb.to_bits(),
                                    "{label}"
                                );
                                assert_eq!(
                                    got.stack_bb.to_bits(),
                                    ref_a.stack_bb.to_bits(),
                                    "{label}"
                                );
                                assert_eq!(
                                    got.postflop_net_bb.to_bits(),
                                    ref_a.postflop_net_bb.to_bits(),
                                    "{label}"
                                );
                                assert_eq!(
                                    got.avg_table_stack_units.to_bits(),
                                    ref_a.avg_table_stack_units.to_bits(),
                                    "{label}"
                                );
                            }
                        }
                    }
                }
            }

            // Verify seat >= 16 triggers clean fallback (`None`)
            let mut p_ge16 = players[0];
            p_ge16.seat_idx = 16;
            assert!(
                analyze_seat_from_pot_meta(
                    &hands[0],
                    &p_ge16,
                    &meta,
                    0,
                    PotReportStackBasis::Effective,
                    None
                )
                .is_none()
            );
        }

        // 2. Compare full Pool report WITH pot_meta.bin vs WITHOUT (read-only + removed sidecar -> superchunk shared path)
        let mut spec = PotReportSpec::default();
        spec.sections.by_hand_strength = true;
        let (with_meta, with_idx) =
            compute_pot_report_with_index(&db, &Subject::AllPlayers, "Pool", &spec, None).unwrap();

        // Corrupt one sidecar and delete the other, then reopen read-only so fallback path runs!
        std::fs::write(pot_meta_sidecar::pot_meta_path(&db.segments()[0]), b"BAD").unwrap();
        let _ = std::fs::remove_file(pot_meta_sidecar::pot_meta_path(&db.segments()[1]));
        let ro_db = Database::open_read_only(&dir).unwrap();
        assert!(pot_meta_sidecar::load_pot_meta(&ro_db.segments()[0]).is_none());
        assert!(pot_meta_sidecar::load_pot_meta(&ro_db.segments()[1]).is_none());
        let (no_meta, _) =
            compute_pot_report_with_index(&ro_db, &Subject::AllPlayers, "Pool", &spec, None)
                .unwrap();

        assert_eq!(with_meta.scanned_hands, no_meta.scanned_hands);
        assert_eq!(with_meta.matched_hands, no_meta.matched_hands);
        assert_eq!(
            serde_json::to_value(&with_meta.summary).unwrap(),
            serde_json::to_value(&no_meta.summary).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&with_meta.by_position).unwrap(),
            serde_json::to_value(&no_meta.by_position).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&with_meta.by_stack).unwrap(),
            serde_json::to_value(&no_meta.by_stack).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&with_meta.by_pot_size).unwrap(),
            serde_json::to_value(&no_meta.by_pot_size).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&with_meta.by_pot_type).unwrap(),
            serde_json::to_value(&no_meta.by_pot_type).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&with_meta.by_hand_strength).unwrap(),
            serde_json::to_value(&no_meta.by_hand_strength).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&with_meta.top_won).unwrap(),
            serde_json::to_value(&no_meta.top_won).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&with_meta.top_lost).unwrap(),
            serde_json::to_value(&no_meta.top_lost).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&with_meta.largest_pots).unwrap(),
            serde_json::to_value(&no_meta.largest_pots).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&with_meta.biggest_ev_diff).unwrap(),
            serde_json::to_value(&no_meta.biggest_ev_diff).unwrap()
        );

        // 3. Zero-event ranking fast path vs cached pot index across sorts
        let idx = with_idx.expect("cached index");
        for sort in [
            PotHandsSort::WonDesc,
            PotHandsSort::LostAsc,
            PotHandsSort::EvBbDesc,
            PotHandsSort::DateDesc,
            PotHandsSort::PotDesc,
        ] {
            let uncached =
                query_pot_report_hands(&ro_db, &Subject::AllPlayers, &spec, None, sort, 0, 20)
                    .unwrap();
            let cached = query_cached_pot_hands(&ro_db, &idx, None, sort, 0, 20).unwrap();
            assert_eq!(uncached.total_count, cached.total_count, "{sort:?}");
            assert_eq!(
                serde_json::to_value(&uncached.items).unwrap(),
                serde_json::to_value(&cached.items).unwrap(),
                "{sort:?}"
            );
        }

        // 4. Parallel tournament_hashes.bin scan parity
        let gg_hero = ro_db.resolve_player_id(Room::GGPoker, "Hero").unwrap().unwrap();
        let gg_v1 = ro_db.resolve_player_id(Room::GGPoker, "Vill1").unwrap().unwrap();
        let thash = ro_db.segments()[1].tournament_hash(0);
        assert_ne!(thash, 0);
        let alias = Subject::alias(
            "Pair",
            vec![
                crate::AliasMember::unbounded(gg_hero),
                crate::AliasMember::unbounded(gg_v1),
            ],
        );
        let t_hands =
            collect_tournament_hands(&ro_db, &alias, Room::GGPoker as u8, thash, 50).unwrap();
        assert_eq!(t_hands.len(), 2);

        drop(ro_db);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave1_audit_pot_report_hot_seats_tombstone_and_ranking_parity() {
        let dir = std::env::temp_dir().join(format!(
            "pd_pots_hot_tomb_parity_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        let bb: i64 = 10_000;
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &["As", "Kd", "7c", "2h", "9s"]
                .iter()
                .map(|t| Card::parse(t).unwrap())
                .collect::<Vec<_>>(),
        );
        let mk_hand = |id: &str, ts: i64, bet_mult: i64, hero_cards: &str| {
            let bet = bet_mult * bb;
            let pot = 6 * bb + 2 * bet;
            canonicalize_and_verify(
                RawParsedHand {
                    room: Room::PokerStars,
                    room_hand_id: id.into(),
                    tournament_id: None,
                    table_name: "HotT".into(),
                    game_type: GameType::Nlh,
                    format: GameFormat::Cash,
                    currency: Currency::Usd,
                    table_max: 6,
                    button_seat: 1,
                    timestamp_utc: ts,
                    sb_units: 5_000,
                    bb_units: bb,
                    ante_units: 0,
                    straddle_units: 0,
                    buyin_cents: 0,
                    bounty_pool_cents: 0,
                    buyin_currency: Currency::Chips,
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
                    seats: vec![
                        RawSeat {
                            seat_no: 1,
                            player_name: "Hero".into(),
                            starting_stack: 100 * bb,
                            bounty: 0,
                            hole_cards: HoleCards::parse_tokens(hero_cards),
                            is_hero: true,
                            is_sitting_out: false,
                            showed_hand: true,
                            mucked_hand: false,
                        },
                        RawSeat {
                            seat_no: 2,
                            player_name: "Vill1".into(),
                            starting_stack: 100 * bb,
                            bounty: 0,
                            hole_cards: HoleCards::parse_tokens("Ks Js"),
                            is_hero: false,
                            is_sitting_out: false,
                            showed_hand: true,
                            mucked_hand: false,
                        },
                        RawSeat {
                            seat_no: 3,
                            player_name: "Vill2".into(),
                            starting_stack: 100 * bb,
                            bounty: 0,
                            hole_cards: HoleCards::EMPTY,
                            is_hero: false,
                            is_sitting_out: false,
                            showed_hand: false,
                            mucked_hand: false,
                        },
                    ],
                    events: vec![
                        RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                        RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                        RawEvent {
                            actor_seat: 1,
                            street: Street::Preflop,
                            action: ActionKind::Raise,
                            amount: 3 * bb,
                            is_raise_to: true,
                            is_allin_marked: false,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent::simple(2, Street::Preflop, ActionKind::Call, 25_000),
                        RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                        RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                        RawEvent::simple(1, Street::Flop, ActionKind::Bet, bet),
                        RawEvent::simple(2, Street::Flop, ActionKind::Call, bet),
                        RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                        RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                        RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                        RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                        RawEvent::simple(1, Street::Showdown, ActionKind::Collect, pot + bb),
                    ],
                    boards: bs,
                    raw_text: format!("Hand {id}"),
                },
                0,
                0,
            )
            .expect("valid 3-seat hand")
        };

        let r1 = db
            .ingest_hands(
                "u1",
                vec![
                    mk_hand("ht_1", 1_760_000_001, 10, "Ah Kh"),
                    mk_hand("ht_2", 1_760_000_002, 20, "Qc Qd"),
                ],
                vec![],
            )
            .unwrap();
        let _r2 = db
            .ingest_hands("u2", vec![mk_hand("ht_3", 1_760_000_003, 30, "Ac Ad")], vec![])
            .unwrap();
        // Compact into 1 multi-upload segment (`header.upload_id == 0`), then tombstone upload 1!
        db.compact_segments().unwrap();
        assert!(db.rollback_upload(r1.upload_id).unwrap());
        assert_eq!(ensure_pot_meta_sidecars(&db), 1);
        assert!(db.segments()[0].has_hand_seats_hot());

        let mut spec = PotReportSpec::default();
        spec.sections.by_hand_strength = false;

        // 1. With both `hand_seats_hot.bin` AND `pot_meta.bin` (zero-Zstd Path A + Path 0/1)
        let rep_hot = compute_pot_report(&db, &Subject::AllPlayers, "Pool", &spec).unwrap();
        let page_won_hot = query_pot_report_hands(
            &db,
            &Subject::AllPlayers,
            &spec,
            None,
            PotHandsSort::WonDesc,
            0,
            20,
        )
        .unwrap();
        let page_pot_hot = query_pot_report_hands(
            &db,
            &Subject::AllPlayers,
            &spec,
            None,
            PotHandsSort::PotDesc,
            0,
            20,
        )
        .unwrap();
        assert_eq!(rep_hot.summary.hands, 3, "only 1 live 3-seat hand remains");
        assert_eq!(page_won_hot.total_count, 3);
        assert_eq!(page_pot_hot.total_count, 3);

        // 2. Remove `hand_seats_hot.bin` & reopen read-only -> Zstd fallback must match bit-exact!
        std::fs::remove_file(
            db.segments()[0].sidecar_path(pd_storage::HAND_SEATS_HOT_FILENAME),
        )
        .unwrap();
        let ro_db = Database::open_read_only(&dir).unwrap();
        assert!(!ro_db.segments()[0].has_hand_seats_hot());
        let rep_ref = compute_pot_report(&ro_db, &Subject::AllPlayers, "Pool", &spec).unwrap();
        let page_won_ref = query_pot_report_hands(
            &ro_db,
            &Subject::AllPlayers,
            &spec,
            None,
            PotHandsSort::WonDesc,
            0,
            20,
        )
        .unwrap();
        let page_pot_ref = query_pot_report_hands(
            &ro_db,
            &Subject::AllPlayers,
            &spec,
            None,
            PotHandsSort::PotDesc,
            0,
            20,
        )
        .unwrap();

        assert_eq!(
            serde_json::to_value(&rep_hot.summary).unwrap(),
            serde_json::to_value(&rep_ref.summary).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&rep_hot.top_won).unwrap(),
            serde_json::to_value(&rep_ref.top_won).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&page_won_hot.items).unwrap(),
            serde_json::to_value(&page_won_ref.items).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&page_pot_hot.items).unwrap(),
            serde_json::to_value(&page_pot_ref.items).unwrap()
        );

        drop(ro_db);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w25_fused_hot_pot_meta_matches_zstd_reference_bit_exact() {
        use pd_model::{
            canonicalize_and_verify, ActionKind, BoardSet, Card, Currency, GameFormat, GameType,
            HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street,
        };
        use pd_storage::Database;

        let dir = std::env::temp_dir().join(format!(
            "pd_pot_w25_fused_parity_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000i64;

        // Build diverse hands: HU BvB SRP, 3-way flop, 3-bet pot, preflop all-in runout,
        // preflop fold-only, tournament bust, cash mixed currencies, and tied top-K hands.
        let mut hands_to_ingest = Vec::new();
        for i in 0..24u64 {
            let is_tourn = i % 3 == 0;
            let saw_flop_hand = i % 4 != 3;
            let mut bs = BoardSet::EMPTY;

            let (seats, events) = if i % 5 == 0 {
                // HU BvB SRP
                let seats = vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "HuHero".into(),
                        starting_stack: 400_000 + (i as i64) * 20_000,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("As Ks"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "HuVillain".into(),
                        starting_stack: 350_000,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Qd Jd"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ];
                let mut evs = vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 20_000),
                ];
                if saw_flop_hand {
                    evs.push(RawEvent::simple(2, Street::Preflop, ActionKind::Call, 15_000));
                    bs.num_boards = 1;
                    bs.lens[0] = 5;
                    bs.boards[0][0] = Card::parse("Ah").unwrap();
                    bs.boards[0][1] = Card::parse("Th").unwrap();
                    bs.boards[0][2] = Card::parse("7s").unwrap();
                    bs.boards[0][3] = Card::parse("2c").unwrap();
                    bs.boards[0][4] = Card::parse("9h").unwrap();
                    evs.push(RawEvent::simple(2, Street::Flop, ActionKind::Check, 0));
                    evs.push(RawEvent::simple(1, Street::Flop, ActionKind::Bet, 125_000));
                    evs.push(RawEvent::simple(2, Street::Flop, ActionKind::Call, 125_000));
                    evs.push(RawEvent::simple(2, Street::Turn, ActionKind::Check, 0));
                    evs.push(RawEvent::simple(1, Street::Turn, ActionKind::Check, 0));
                    evs.push(RawEvent::simple(2, Street::River, ActionKind::Check, 0));
                    evs.push(RawEvent::simple(1, Street::River, ActionKind::Check, 0));
                    evs.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 300_000));
                } else {
                    evs.push(RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0));
                    evs.push(RawEvent::simple(
                        1,
                        Street::Preflop,
                        ActionKind::UncalledReturn,
                        15_000,
                    ));
                    evs.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 20_000));
                }
                (seats, evs)
            } else {
                // 4-handed with varied pot types (SRP, 3-bet, preflop all-in + bust, 3-way flop)
                let allin_pf_hand = i % 6 == 1;
                let three_bet_hand = i % 6 == 2;
                let three_way_hand = i % 6 == 4;
                let names = ["P0", "P1", "P2", "P3"];
                let cards = ["Ac Ad", "Kc Kd", "Qc Qd", "Jc Jd"];
                let seats: Vec<RawSeat> = (0..4usize)
                    .map(|s| RawSeat {
                        seat_no: (s + 1) as u8,
                        player_name: names[s].into(),
                        starting_stack: if s == 3 && allin_pf_hand {
                            100_000
                        } else {
                            500_000 + (s as i64) * 100_000
                        },
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens(cards[s]),
                        is_hero: s == 0,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    })
                    .collect();
                // button_seat = 2 => seat 3 = SB, seat 4 = BB, seat 1 = CO, seat 2 = BTN
                let mut evs = vec![
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(4, Street::Preflop, ActionKind::PostBb, bb),
                ];
                if allin_pf_hand {
                    bs.num_boards = 1;
                    bs.lens[0] = 5;
                    bs.boards[0][0] = Card::parse("Ah").unwrap();
                    bs.boards[0][1] = Card::parse("Th").unwrap();
                    bs.boards[0][2] = Card::parse("7s").unwrap();
                    bs.boards[0][3] = Card::parse("2c").unwrap();
                    bs.boards[0][4] = Card::parse("9h").unwrap();
                    evs.push(RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0));
                    evs.push(RawEvent::simple(2, Street::Preflop, ActionKind::Raise, 100_000));
                    evs.push(RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0));
                    evs.push(RawEvent::simple(4, Street::Preflop, ActionKind::AllIn, 90_000));
                    evs.push(RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 205_000));
                } else if three_bet_hand {
                    evs.push(RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 25_000));
                    evs.push(RawEvent::simple(2, Street::Preflop, ActionKind::Raise, 80_000));
                    evs.push(RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0));
                    evs.push(RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0));
                    if saw_flop_hand {
                        evs.push(RawEvent::simple(1, Street::Preflop, ActionKind::Call, 55_000));
                        bs.num_boards = 1;
                        bs.lens[0] = 3;
                        bs.boards[0][0] = Card::parse("Ah").unwrap();
                        bs.boards[0][1] = Card::parse("Th").unwrap();
                        bs.boards[0][2] = Card::parse("7s").unwrap();
                        evs.push(RawEvent::simple(1, Street::Flop, ActionKind::Check, 0));
                        evs.push(RawEvent::simple(2, Street::Flop, ActionKind::Bet, 90_000));
                        evs.push(RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0));
                        evs.push(RawEvent::simple(
                            2,
                            Street::Flop,
                            ActionKind::UncalledReturn,
                            90_000,
                        ));
                        evs.push(RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 175_000));
                    } else {
                        evs.push(RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0));
                        evs.push(RawEvent::simple(
                            2,
                            Street::Preflop,
                            ActionKind::UncalledReturn,
                            55_000,
                        ));
                        evs.push(RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 65_000));
                    }
                } else if three_way_hand && saw_flop_hand {
                    bs.num_boards = 1;
                    bs.lens[0] = 5;
                    bs.boards[0][0] = Card::parse("Ah").unwrap();
                    bs.boards[0][1] = Card::parse("Th").unwrap();
                    bs.boards[0][2] = Card::parse("7s").unwrap();
                    bs.boards[0][3] = Card::parse("2c").unwrap();
                    bs.boards[0][4] = Card::parse("9h").unwrap();
                    evs.push(RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 25_000));
                    evs.push(RawEvent::simple(2, Street::Preflop, ActionKind::Call, 25_000));
                    evs.push(RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0));
                    evs.push(RawEvent::simple(4, Street::Preflop, ActionKind::Call, 15_000));
                    evs.push(RawEvent::simple(4, Street::Flop, ActionKind::Check, 0));
                    evs.push(RawEvent::simple(1, Street::Flop, ActionKind::Bet, 40_000));
                    evs.push(RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0));
                    evs.push(RawEvent::simple(4, Street::Flop, ActionKind::Call, 40_000));
                    evs.push(RawEvent::simple(4, Street::Turn, ActionKind::Check, 0));
                    evs.push(RawEvent::simple(1, Street::Turn, ActionKind::Check, 0));
                    evs.push(RawEvent::simple(4, Street::River, ActionKind::Check, 0));
                    evs.push(RawEvent::simple(1, Street::River, ActionKind::Check, 0));
                    evs.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 160_000));
                } else {
                    evs.push(RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0));
                    evs.push(RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0));
                    evs.push(RawEvent::simple(3, Street::Preflop, ActionKind::Raise, 25_000));
                    evs.push(RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0));
                    evs.push(RawEvent::simple(
                        3,
                        Street::Preflop,
                        ActionKind::UncalledReturn,
                        20_000,
                    ));
                    evs.push(RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 20_000));
                }
                (seats, evs)
            };

            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: format!("w25_pot_{i}"),
                tournament_id: is_tourn.then(|| format!("T{}", i / 6)),
                table_name: "T".into(),
                game_type: GameType::Nlh,
                format: if is_tourn {
                    GameFormat::Mtt
                } else {
                    GameFormat::Cash
                },
                currency: if is_tourn {
                    Currency::Chips
                } else if i % 4 == 0 {
                    Currency::Eur
                } else {
                    Currency::Usd
                },
                table_max: 6,
                button_seat: if i % 5 == 0 { 1 } else { 2 },
                timestamp_utc: 1_760_100_000 + i as i64,
                sb_units: 5_000,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: if is_tourn { 1000 } else { 0 },
                bounty_pool_cents: 0,
                buyin_currency: Currency::Usd,
                buyin_known: is_tourn,
                tournament_level: if is_tourn { 1 } else { 0 },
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
                boards: bs,
                raw_text: format!("Hand #{i}"),
            };
            hands_to_ingest.push(canonicalize_and_verify(raw, 1, i as u32).unwrap());
        }

        db.ingest_hands("w25_batch", hands_to_ingest, vec![]).unwrap();
        assert_eq!(ensure_pot_meta_sidecars(&db), 1);
        assert!(db.segments()[0].has_hand_seats_hot());

        // Test multiple spec variants: unfiltered default, no-by-pos, filtered pot_types/stas/Postflop/Own
        let mut specs: Vec<PotReportSpec> = Vec::new();
        {
            let mut s = PotReportSpec::default();
            s.sections.by_hand_strength = false;
            specs.push(s);
        }
        {
            let mut s = PotReportSpec::default();
            s.sections.by_hand_strength = false;
            s.sections.by_position = false;
            specs.push(s);
        }
        {
            let mut s = PotReportSpec::default();
            s.sections.by_hand_strength = false;
            s.pot_types = vec![PotTypeFilter::Srp, PotTypeFilter::Bvb];
            s.min_pot_bb = Some(5.0);
            s.max_pot_bb = Some(40.0);
            s.stack_basis = PotReportStackBasis::Own;
            s.min_stack_bb = Some(20.0);
            s.net_scope = NetThresholdScope::Postflop;
            s.min_abs_net_bb = Some(2.0);
            specs.push(s);
        }
        {
            let mut s = PotReportSpec::default();
            s.sections.by_hand_strength = false;
            s.stas_tags = vec![StasFilterTag::Way3Flop, StasFilterTag::AllinPf];
            s.filter.allin_mode = AllInMode::H2n15Bb;
            specs.push(s);
        }
        // Wave 4 unified Pass A + Pass B (`by_hand_strength = true`) across all 4 strength streets!
        for hs_street in [
            HandStrengthStreet::Flop,
            HandStrengthStreet::Turn,
            HandStrengthStreet::River,
            HandStrengthStreet::Last,
        ] {
            let mut s = PotReportSpec::default();
            s.sections.by_hand_strength = true;
            s.hand_strength_street = hs_street;
            specs.push(s);
        }
        {
            let mut s = PotReportSpec::default();
            s.sections.by_hand_strength = true;
            s.sections.by_position = false;
            s.pot_types = vec![PotTypeFilter::Srp, PotTypeFilter::Bvb];
            s.min_pot_bb = Some(4.0);
            specs.push(s);
        }

        let hot_results: Vec<PotReportResult> = specs
            .iter()
            .map(|spec| compute_pot_report(&db, &Subject::AllPlayers, "Pool", spec).unwrap())
            .collect();

        // Remove BOTH `hand_seats_hot.bin` and `pot_meta.bin` and compare vs pure Zstd event replay!
        let _ = std::fs::remove_file(
            db.segments()[0].sidecar_path(pd_storage::HAND_SEATS_HOT_FILENAME),
        );
        let _ = std::fs::remove_file(
            db.segments()[0].sidecar_path(pot_meta_sidecar::POT_META_FILENAME),
        );
        let ro_db = Database::open_read_only(&dir).unwrap();
        assert!(!ro_db.segments()[0].has_hand_seats_hot());

        for (idx, (spec, mut hot)) in specs.iter().zip(hot_results).enumerate() {
            let mut zstd = compute_pot_report(&ro_db, &Subject::AllPlayers, "Pool", spec).unwrap();
            hot.eval_ms = 0.0;
            zstd.eval_ms = 0.0;
            assert_eq!(
                serde_json::to_value(&hot).unwrap(),
                serde_json::to_value(&zstd).unwrap(),
                "spec #{idx} mismatch between fused hot+pot_meta and Zstd reference"
            );
        }

        drop(ro_db);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
