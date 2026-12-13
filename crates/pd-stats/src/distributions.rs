use crate::decisions_sidecar::{
    CompactLineToken, HandLineMeta, HotDecNumRec, HotDecRec, SegmentDecisionsSidecar,
    DECISIONS_HOT_FILENAME, DECISIONS_LINES_FILENAME, DECISIONS_NUM_FILENAME,
    SEAT_FLAG_NEEDS_FULL_REPLAY,
};
use crate::drilldown::{DrilldownEntry, HandDrilldownResult, HandSet};
use crate::error::{Result, StatsError};
use crate::query::{
    canonical_hero_position, canonical_table_position, AllInMode, QueryFilter, Subject,
};
use crate::vm::{
    collect_seg_groups_from_slice, db_has_live_overlays, exact_preflop_flags_without_replay,
    load_tombstoned_set, poll_cancel, stats_pool, ActionMask, CompiledBatch, DecisionCtx, EvalView,
    EventSuperchunkCursor, HandScratch, MultiSeatScratch, PlainStatDef, Pred, ReplayOpts,
    StatAccumulator, StatDef, StatEngine, StatRegistry, StatResult, StatScope, StatValueMode,
    DTAG_HERO_PFR, DTAG_HERO_VPIP, DTAG_IS_MODE_ALLIN, DTAG_IS_PFA, HOT_EXACT_ACT, HOT_EXACT_OPP,
    HTAG_SAW_FLOP, POOL_EVENT_SUPERCHUNK_BLOCKS, POOL_NORMAL_SEG_MAX_PH,
};
use pd_equity::classify::{
    classify_hand, unpack_draws, unpack_hand_class, unpack_postflop_category, HandClass,
    PostflopCategory,
};
use pd_model::{
    pf_flags, ratio_bp, ActionKind, Card, EventV2Rec, GameType, HandRec, PlayerHandRec, Position,
    Room, Street, Units, UNIT_SCALE,
};
use pd_storage::segment::{EventCursor, PlayerEventCache};
use pd_storage::{Database, SegmentReader};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;

/// Canonical sizing bases computed strictly in exact integer basis points (`10_000 = 100%` or `1.00x` or `1.00 bb`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum SizingBasis {
    /// H2N `AmountToPot`: `effective_amount / pot_before` in basis points (`5500 = 55.00%`).
    AmountToPot,
    /// H2N `AmountToInitialPot`: `effective_amount / street_initial_pot` in basis points.
    AmountToInitialPot,
    /// H2N `AmountToPrevAction`: `total_street_bet / facing_bet_before` in bp (`25_000 = 2.50x`).
    AmountToPrevAction,
    /// PokerLens `pot_pct`: `raise_increment / pot_after_call` (or `effective_amount / pot_before` for bets) in bp.
    PlPotPct,
    /// Bet/raise total in big blinds (`10_000 = 1.00 bb`, `25_000 = 2.50 bb`).
    InBB,
}

impl SizingBasis {
    #[inline]
    pub(crate) fn measure_bp(self, dec: &DecisionCtx, bb_units: Units) -> Option<i64> {
        match self {
            Self::AmountToPot => dec.size_to_pot_bp(),
            Self::AmountToInitialPot => dec.size_to_initial_pot_bp(),
            Self::AmountToPrevAction => dec.size_to_prev_action_bp(bb_units),
            Self::PlPotPct => dec.size_pl_pot_pct_bp(),
            Self::InBB => dec.size_in_bb_bp(bb_units),
        }
    }

    #[inline]
    pub(crate) fn measure_facing_bp(self, dec: &DecisionCtx, bb_units: Units) -> Option<i64> {
        match self {
            Self::AmountToPot => dec.facing_size_to_pot_bp(),
            Self::AmountToInitialPot => dec.facing_size_to_initial_pot_bp(),
            Self::AmountToPrevAction => dec.facing_size_to_prev_action_bp(bb_units),
            Self::PlPotPct => dec.facing_size_pl_pot_pct_bp(),
            Self::InBB => dec.facing_size_in_bb_bp(bb_units),
        }
    }
}

/// Half-open `[lo_bp, hi_bp)` integer basis-point bucket definition (ZERO float boundary drift!).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SizingBucketDef {
    pub label: String,
    pub lo_bp: i64,
    /// Exclusive upper bound in bp (`None` = `+∞`).
    pub hi_bp: Option<i64>,
}

impl SizingBucketDef {
    pub fn new(label: impl Into<String>, lo_bp: i64, hi_bp: Option<i64>) -> Self {
        Self {
            label: label.into(),
            lo_bp,
            hi_bp,
        }
    }

    /// Half-open containment test: `lo_bp <= val_bp < hi_bp`.
    #[inline]
    pub fn contains_bp(&self, val_bp: i64) -> bool {
        val_bp >= self.lo_bp && self.hi_bp.is_none_or(|hi| val_bp < hi)
    }
}

/// Build contiguous half-open `[lo, hi)` buckets from integer percentage edges (e.g. `&[0, 25, 35, 45, 55, 67, 80, 100, 130, 200]`).
/// Last bucket is `[last_edge%, +∞)`.
pub fn buckets_from_pct_edges(edges_pct: &[i64]) -> Vec<SizingBucketDef> {
    if edges_pct.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(edges_pct.len());
    for i in 0..edges_pct.len() {
        let lo = edges_pct[i];
        if i + 1 < edges_pct.len() {
            let hi = edges_pct[i + 1];
            out.push(SizingBucketDef::new(
                format!("{lo}-{hi}%"),
                lo * 100,
                Some(hi * 100),
            ));
        } else {
            out.push(SizingBucketDef::new(format!("{lo}%+"), lo * 100, None));
        }
    }
    out
}

/// Build contiguous half-open `[lo, hi)` buckets from BB edges (e.g. `&[0.0, 2.0, 2.25, 2.5, 3.0, 3.5, 4.5, 6.0]`).
pub fn buckets_from_bb_edges(edges_bb: &[f64]) -> Vec<SizingBucketDef> {
    if edges_bb.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(edges_bb.len());
    for i in 0..edges_bb.len() {
        let lo = edges_bb[i];
        let lo_bp = (lo * 10_000.0).round() as i64;
        if i + 1 < edges_bb.len() {
            let hi = edges_bb[i + 1];
            let hi_bp = (hi * 10_000.0).round() as i64;
            out.push(SizingBucketDef::new(
                format!("{lo}-{hi}bb"),
                lo_bp,
                Some(hi_bp),
            ));
        } else {
            out.push(SizingBucketDef::new(format!("{lo}bb+"), lo_bp, None));
        }
    }
    out
}

/// Build contiguous half-open `[lo, hi)` buckets from raise-multiple edges (e.g. `&[0.0, 2.0, 2.5, 3.0, 3.5, 4.0, 5.0]`).
pub fn buckets_from_multiple_edges(edges_x: &[f64]) -> Vec<SizingBucketDef> {
    if edges_x.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(edges_x.len());
    for i in 0..edges_x.len() {
        let lo = edges_x[i];
        let lo_bp = (lo * 10_000.0).round() as i64;
        if i + 1 < edges_x.len() {
            let hi = edges_x[i + 1];
            let hi_bp = (hi * 10_000.0).round() as i64;
            out.push(SizingBucketDef::new(
                format!("{lo}-{hi}x"),
                lo_bp,
                Some(hi_bp),
            ));
        } else {
            out.push(SizingBucketDef::new(format!("{lo}x+"), lo_bp, None));
        }
    }
    out
}

/// Default postflop pot-percentage sizing buckets (`[lo, hi)` basis-point intervals).
/// Half-open exact integer intervals `[lo, hi)` so 55.00% (`5500 bp`) falls cleanly into `[55%, 67%)` with zero float drift.
pub fn default_postflop_pot_buckets() -> Vec<SizingBucketDef> {
    buckets_from_pct_edges(&[0, 25, 35, 45, 55, 67, 80, 100, 130, 200])
}

/// Canonical 7-row H2N Extended Popup postflop sizing buckets (`<=25%`, `25-40%`, `40-60%`, `60-90%`, `90-110%`, `110-175%`, `175%+`).
/// Uses `+1 bp` half-open upper bounds so exact boundary percentages (e.g. `25.00% = 2500 bp`) land in `≤25%` matching `SizingBucketsConfig`.
pub fn h2n_postflop_pot_buckets() -> Vec<SizingBucketDef> {
    vec![
        SizingBucketDef::new("≤25%", 0, Some(2501)),
        SizingBucketDef::new("25–40%", 2501, Some(4001)),
        SizingBucketDef::new("40–60%", 4001, Some(6001)),
        SizingBucketDef::new("60–90%", 6001, Some(9001)),
        SizingBucketDef::new("90–110%", 9001, Some(11001)),
        SizingBucketDef::new("110–175%", 11001, Some(17501)),
        SizingBucketDef::new("175%+", 17501, None),
    ]
}

// ============================================================================
// H2N5 Extended Popup 19-Class Postflop Strength & Next Action Counters
// ============================================================================

/// 19 mutually-exclusive postflop hand-strength classes (Trash..Full House+), matching H2N3 Extended Popup.
pub const H2N_STRENGTH_SLOTS: usize = 19;

/// Metadata for each of the 19 postflop hand-strength slots: `(key, label_ru, color_hex, is_weak)`.
pub const H2N_STRENGTH_META: [(&str, &str, &str, bool); H2N_STRENGTH_SLOTS] = [
    ("trash", "Воздух", "#6fd6e8", true),
    ("air_1_over", "1 оверкарта", "#d64cd6", true),
    ("air_2_over", "2 оверкарты", "#a434c9", true),
    ("gutshot", "Гатшот", "#31dc45", true),
    ("oesd", "Стрит-дро", "#1cb252", true),
    ("flush_draw", "Флеш-дро", "#137c42", true),
    ("underpair", "Андерпара", "#5672f2", false),
    ("weak_pair", "Слабая пара", "#6c5ce7", false),
    ("third_pair", "Третья пара", "#4454c4", false),
    ("second_pair", "Вторая пара", "#2f57e5", false),
    ("top_pair_weak", "Топ-пара (сл.)", "#f0a250", false),
    ("top_pair_strong", "Топ-пара (сил.)", "#e27428", false),
    ("overpair", "Оверпара", "#c94c2c", false),
    ("two_pair", "Две пары", "#e55d5d", false),
    ("trips", "Трипс", "#d63c5e", false),
    ("set", "Сет", "#b82a49", false),
    ("straight", "Стрит", "#9b1f3b", false),
    ("flush", "Флеш", "#7e172e", false),
    ("full_house_plus", "Фулл+", "#5e1123", false),
];

/// Returns `true` for non-made / weak hands (`Trash`, `High cards`, `Draws` — slots `0..=5`).
#[inline]
pub const fn is_weak_strength_slot(slot: u8) -> bool {
    slot <= 5
}

#[inline]
fn map_class_and_draws_to_slot(cls: HandClass, fd: bool, oesd: bool, gutshot: bool) -> u8 {
    match cls {
        HandClass::Air | HandClass::AirOneOver | HandClass::AirTwoOver => {
            if fd {
                5
            } else if oesd {
                4
            } else if gutshot {
                3
            } else {
                cls as u8 // 0=Trash, 1=1 Over, 2=2 Over
            }
        }
        HandClass::Underpair => 6,
        HandClass::WeakPair => 7,
        HandClass::ThirdPair => 8,
        HandClass::SecondPair => 9,
        HandClass::TopPairWeakKicker => 10,
        HandClass::TopPairStrongKicker => 11,
        HandClass::Overpair => 12,
        HandClass::TwoPair => 13,
        HandClass::Trips => 14,
        HandClass::Set => 15,
        HandClass::Straight => 16,
        HandClass::Flush => 17,
        HandClass::FullHousePlus => 18,
    }
}

/// Resolve mutually-exclusive 19-slot H2N postflop hand strength at `street` (O(1) unpack with on-the-fly fallback).
#[inline]
pub fn resolve_postflop_strength_slot(
    hand: &HandRec,
    player: &PlayerHandRec,
    street: Street,
) -> Option<u8> {
    let raw = match street {
        Street::Flop => player.flop_hand_class,
        Street::Turn => player.turn_hand_class,
        Street::River => player.river_hand_class,
        _ => return None,
    };
    if raw != 0 {
        let cls = unpack_hand_class(raw)?;
        let (fd, oesd, gs) = unpack_draws(raw);
        return Some(map_class_and_draws_to_slot(cls, fd, oesd, gs));
    }
    let need = match street {
        Street::Flop => 3usize,
        Street::Turn => 4usize,
        Street::River => 5usize,
        _ => return None,
    };
    let hl = (player.hole_len as usize).min(6);
    let need_hole = GameType::from_u8(hand.game_type).hole_card_count() as usize;
    if hl >= need_hole && (hand.board_lens[0] as usize) >= need {
        let mut hole = [Card::NONE; 6];
        for i in 0..hl {
            hole[i] = Card(player.hole_cards[i]);
        }
        let mut board = [Card::NONE; 5];
        for i in 0..need {
            board[i] = Card(hand.boards[i]);
        }
        let f = classify_hand(&hole[..hl], &board[..need])?;
        let (fd, oesd, gs) = unpack_draws(f.packed);
        return Some(map_class_and_draws_to_slot(f.hand_class, fd, oesd, gs));
    }
    None
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FcrCounts {
    pub fold: u64,
    pub call: u64,
    pub raise: u64,
}

impl FcrCounts {
    #[inline]
    pub const fn total(self) -> u64 {
        self.fold + self.call + self.raise
    }

    #[inline]
    pub fn record(&mut self, code: u8) {
        match code {
            0 => self.fold += 1,
            1 => self.call += 1,
            2 => self.raise += 1,
            _ => {}
        }
    }

    #[inline]
    pub fn merge(&mut self, other: Self) {
        self.fold += other.fold;
        self.call += other.call;
        self.raise += other.raise;
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BxCounts {
    pub bet: u64,
    pub check: u64,
}

impl BxCounts {
    #[inline]
    pub const fn total(self) -> u64 {
        self.bet + self.check
    }

    #[inline]
    pub fn record(&mut self, code: u8) {
        match code {
            0 => self.bet += 1,
            1 => self.check += 1,
            _ => {}
        }
    }

    #[inline]
    pub fn merge(&mut self, other: Self) {
        self.bet += other.bet;
        self.check += other.check;
    }
}

/// Scan `events` strictly after `dec.event_idx` for:
/// 1. Immediate Villain F/C/R response on the same street (when Hero bet/raised),
/// 2. Hero's first F/C/R (facing a bet) or B/X (unopened) on the next betting street.
#[inline]
fn scan_next_actions(
    events: &[EventV2Rec],
    dec: &DecisionCtx,
    hero_seat: u8,
) -> (Option<u8>, Option<u8>, Option<u8>) {
    let start = (dec.event_idx as usize) + 1;
    if start >= events.len() {
        return (None, None, None);
    }
    let cur_st = dec.street as u8;
    let next_st = cur_st.saturating_add(1);
    let hero_aggr = matches!(dec.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn);

    let mut villain_resp: Option<u8> = None; // 0=F, 1=C, 2=R (priority R > C > F)
    let mut hero_next_fcr: Option<u8> = None;
    let mut hero_next_bx: Option<u8> = None;
    let mut facing_bet_next = false;

    for ev in &events[start..] {
        let st = ev.street;
        if st == Street::Meta as u8 {
            continue;
        }
        if st == cur_st {
            if hero_aggr && ev.actor_seat != hero_seat {
                let act = ActionKind::from_u8(ev.action);
                match act {
                    ActionKind::Raise | ActionKind::AllIn => {
                        // Raise (or jam over bet) overrides Call/Fold
                        if ev.total_street_bet > dec.total_street_bet || act == ActionKind::Raise {
                            villain_resp = Some(2);
                        } else if villain_resp.is_none() || villain_resp == Some(0) {
                            villain_resp = Some(1);
                        }
                    }
                    ActionKind::Call => {
                        if villain_resp != Some(2) {
                            villain_resp = Some(1);
                        }
                    }
                    ActionKind::Fold => {
                        if villain_resp.is_none() {
                            villain_resp = Some(0);
                        }
                    }
                    _ => {}
                }
            }
        } else if next_st <= 3 && st == next_st {
            let act = ActionKind::from_u8(ev.action);
            if !act.is_decision() {
                continue;
            }
            if ev.actor_seat == hero_seat {
                if facing_bet_next {
                    hero_next_fcr = match act {
                        ActionKind::Fold => Some(0),
                        ActionKind::Call => Some(1),
                        ActionKind::Raise | ActionKind::Bet | ActionKind::AllIn => Some(2),
                        _ => None,
                    };
                } else {
                    hero_next_bx = match act {
                        ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => Some(0),
                        ActionKind::Check => Some(1),
                        _ => None,
                    };
                }
                break;
            } else if matches!(act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn) {
                facing_bet_next = true;
            }
        } else if st > next_st {
            break;
        }
    }

    (villain_resp, hero_next_fcr, hero_next_bx)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HandStrengthClassBucket {
    pub slot: u8,
    pub key: String,
    pub label: String,
    pub color: String,
    pub is_weak: bool,
    pub count: u64,
    pub ev_from_node_bb_sum: f64,
    pub net_bb_sum: f64,
    pub sample_hand_uids: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PostflopDiagram19 {
    pub classes: Vec<HandStrengthClassBucket>,
    pub classified_count: u64,
    pub unclassified_count: u64,
}

impl PostflopDiagram19 {
    pub fn empty() -> Self {
        let classes = H2N_STRENGTH_META
            .iter()
            .enumerate()
            .map(|(i, &(key, label, color, is_weak))| HandStrengthClassBucket {
                slot: i as u8,
                key: key.to_string(),
                label: label.to_string(),
                color: color.to_string(),
                is_weak,
                count: 0,
                ev_from_node_bb_sum: 0.0,
                net_bb_sum: 0.0,
                sample_hand_uids: Vec::new(),
            })
            .collect();
        Self {
            classes,
            classified_count: 0,
            unclassified_count: 0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtendedStatSummary {
    pub won_hand_cases: u64,
    pub went_to_sd_cases: u64,
    pub won_at_sd_cases: u64,
    pub known_strength_count: u64,
    pub weak_count: u64,
    pub weak_ev_bb_sum: f64,
    pub strength_counts: [u64; H2N_STRENGTH_SLOTS],
    pub next_villain_fcr: FcrCounts,
    pub next_hero_fcr: FcrCounts,
    pub next_hero_bx: BxCounts,
}

impl ExtendedStatSummary {
    fn merge(&mut self, other: &Self) {
        self.won_hand_cases += other.won_hand_cases;
        self.went_to_sd_cases += other.went_to_sd_cases;
        self.won_at_sd_cases += other.won_at_sd_cases;
        self.known_strength_count += other.known_strength_count;
        self.weak_count += other.weak_count;
        self.weak_ev_bb_sum += other.weak_ev_bb_sum;
        for i in 0..H2N_STRENGTH_SLOTS {
            self.strength_counts[i] += other.strength_counts[i];
        }
        self.next_villain_fcr.merge(other.next_villain_fcr);
        self.next_hero_fcr.merge(other.next_hero_fcr);
        self.next_hero_bx.merge(other.next_hero_bx);
    }
}

/// Default preflop open/bet sizing buckets in BB (`10_000 bp = 1.00 bb`).
pub fn default_preflop_bb_buckets() -> Vec<SizingBucketDef> {
    buckets_from_bb_edges(&[0.0, 2.0, 2.25, 2.5, 3.0, 3.5, 4.5, 6.0])
}

/// Default raise-multiple buckets (`10_000 bp = 1.00x`).
pub fn default_raise_multiple_buckets() -> Vec<SizingBucketDef> {
    buckets_from_multiple_edges(&[0.0, 2.0, 2.5, 3.0, 3.5, 4.0, 5.0])
}

pub fn default_buckets_for_basis(basis: SizingBasis) -> Vec<SizingBucketDef> {
    match basis {
        SizingBasis::AmountToPot | SizingBasis::AmountToInitialPot | SizingBasis::PlPotPct => {
            default_postflop_pot_buckets()
        }
        SizingBasis::AmountToPrevAction => default_raise_multiple_buckets(),
        SizingBasis::InBB => default_preflop_bb_buckets(),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SizingBucket {
    pub index: usize,
    pub label: String,
    pub lo_bp: i64,
    pub hi_bp: Option<i64>,
    pub count: u64,
    /// Opportunities in this bucket (populated when `is_facing_bet == true`: how many times Hero faced this opponent sizing).
    #[serde(default)]
    pub opps: u64,
    /// Action frequency inside this bucket (`100.0 * count / opps` when `is_facing_bet == true`, e.g. Fold % vs 40–60% CBet).
    #[serde(default)]
    pub action_pct: Option<f64>,
    /// Percentage share of sized actions in this histogram (`100.0 * count / total_sized_actions`, `None` when 0).
    pub share_of_street: Option<f64>,
    /// Percentage share of total opportunities (`100.0 * count / total_opps`, `None` when 0).
    pub share_of_opps: Option<f64>,
    pub ev_from_node_bb_sum: f64,
    pub net_bb_sum: f64,
    /// Arithmetic mean sizing in basis points (`None` when `count == 0`, NO median).
    pub mean_size_bp: Option<f64>,
    pub min_size_bp: Option<i64>,
    pub max_size_bp: Option<i64>,
    pub known_strength_count: u64,
    pub weak_count: u64,
    pub strength_counts: [u64; H2N_STRENGTH_SLOTS],
    pub next_villain_fcr: FcrCounts,
    pub next_hero_fcr: FcrCounts,
    pub next_hero_bx: BxCounts,
    pub sample_hand_uids: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SizingHistogram {
    pub basis: SizingBasis,
    /// `true` when buckets measure the OPPONENT'S bet/raise sizing that Hero faced (e.g. Fold vs CBet, Call vs 3Bet);
    /// `false` when buckets measure Hero's own bet/raise sizing (e.g. CBet, RFI, Raise vs CBet).
    #[serde(default)]
    pub is_facing_bet: bool,
    pub total_sized_actions: u64,
    pub total_opps: u64,
    pub allin_count: u64,
    pub mean_size_bp: Option<f64>,
    pub min_size_bp: Option<i64>,
    pub max_size_bp: Option<i64>,
    pub buckets: Vec<SizingBucket>,
}

/// Locate the half-open `[lo_bp, hi_bp)` bucket index for `val_bp`.
#[inline]
pub fn find_bucket_index(defs: &[SizingBucketDef], val_bp: i64) -> Option<usize> {
    for (idx, b) in defs.iter().enumerate() {
        if b.contains_bp(val_bp) {
            return Some(idx);
        }
    }
    None
}

// ============================================================================
// 13x13 Hand Matrix (`[Cell169; 169]`)
// ============================================================================

const MATRIX_RANKS: [char; 13] = ['A', 'K', 'Q', 'J', 'T', '9', '8', '7', '6', '5', '4', '3', '2'];

/// Human-readable canonical combo label (`0 => "AA"`, `1 => "AKs"`, `13 => "AKo"`, `168 => "22"`).
pub fn combo_169_label(idx: u8) -> String {
    let i = (idx as usize).min(168);
    let r = i / 13;
    let c = i % 13;
    if r == c {
        format!("{}{}", MATRIX_RANKS[r], MATRIX_RANKS[c])
    } else if r < c {
        format!("{}{}s", MATRIX_RANKS[r], MATRIX_RANKS[c])
    } else {
        format!("{}{}o", MATRIX_RANKS[c], MATRIX_RANKS[r])
    }
}

/// Parse a canonical 13x13 label (`"AA"`, `"AKs"`, `"AKo"`, `"72o"`) back to `0..=168`.
pub fn parse_combo_169_label(s: &str) -> Option<u8> {
    let bytes = s.trim().as_bytes();
    if bytes.len() < 2 || bytes.len() > 3 {
        return None;
    }
    let idx_of = |ch: u8| -> Option<usize> {
        let up = ch.to_ascii_uppercase() as char;
        MATRIX_RANKS.iter().position(|&r| r == up)
    };
    let r1 = idx_of(bytes[0])?;
    let r2 = idx_of(bytes[1])?;
    let (hi, lo) = if r1 <= r2 { (r1, r2) } else { (r2, r1) };
    if hi == lo {
        Some((hi * 13 + hi) as u8)
    } else if bytes.len() == 3 {
        match bytes[2].to_ascii_lowercase() {
            b's' => Some((hi * 13 + lo) as u8),
            b'o' => Some((lo * 13 + hi) as u8),
            _ => None,
        }
    } else {
        None
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Cell169 {
    pub combo_index: u8,
    pub label: String,
    pub opps: u64,
    pub actions: u64,
    pub fold: u64,
    pub check: u64,
    pub call: u64,
    pub bet_raise: u64,
    pub allin: u64,
    pub ev_bb_sum: f64,
    #[serde(default)]
    pub action_ev_bb_sum: f64,
    pub net_bb_sum: f64,
    #[serde(default)]
    pub action_net_bb_sum: f64,
    pub hand_uids: Vec<u64>,
}

impl Cell169 {
    fn new(idx: u8) -> Self {
        Self {
            combo_index: idx,
            label: combo_169_label(idx),
            ..Self::default()
        }
    }
}

mod serde_cells_169 {
    use super::Cell169;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S>(cells: &Box<[Cell169; 169]>, s: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        cells.as_slice().serialize(s)
    }

    pub fn deserialize<'de, D>(d: D) -> std::result::Result<Box<[Cell169; 169]>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let vec: Vec<Cell169> = Vec::deserialize(d)?;
        let boxed: Box<[Cell169; 169]> = vec.into_boxed_slice().try_into().map_err(|v: Box<[Cell169]>| {
            serde::de::Error::invalid_length(v.len(), &"exactly 169 Cell169 entries")
        })?;
        Ok(boxed)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Matrix13x13 {
    #[serde(with = "serde_cells_169")]
    pub cells: Box<[Cell169; 169]>,
    pub known_hands: u64,
    pub unknown_hands: u64,
}

impl Matrix13x13 {
    pub fn empty() -> Self {
        let vec: Vec<Cell169> = (0..169u8).map(Cell169::new).collect();
        let cells: Box<[Cell169; 169]> = vec.into_boxed_slice().try_into().expect("169 cells");
        Self {
            cells,
            known_hands: 0,
            unknown_hands: 0,
        }
    }

    #[inline]
    pub fn cell(&self, idx: u8) -> &Cell169 {
        &self.cells[idx as usize]
    }
}

// ============================================================================
// 6 Postflop Hand Categories (`Air / Draw / Weak / Medium / Strong / Monster`)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CategoryBucket {
    pub category: PostflopCategory,
    pub label: String,
    pub count: u64,
    pub actions: u64,
    pub fold: u64,
    pub check: u64,
    pub call: u64,
    pub bet_raise: u64,
    pub allin: u64,
    pub ev_bb_sum: f64,
    #[serde(default)]
    pub action_ev_bb_sum: f64,
    pub net_bb_sum: f64,
    #[serde(default)]
    pub action_net_bb_sum: f64,
    pub sample_hand_uids: Vec<u64>,
}

impl CategoryBucket {
    fn new(category: PostflopCategory) -> Self {
        Self {
            category,
            label: category.as_str().to_string(),
            count: 0,
            actions: 0,
            fold: 0,
            check: 0,
            call: 0,
            bet_raise: 0,
            allin: 0,
            ev_bb_sum: 0.0,
            action_ev_bb_sum: 0.0,
            net_bb_sum: 0.0,
            action_net_bb_sum: 0.0,
            sample_hand_uids: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PostflopCategoryBreakdown {
    /// Indexed by `PostflopCategory as usize`: `0=Air, 1=Draw, 2=Weak, 3=Medium, 4=Strong, 5=Monster`.
    pub categories: [CategoryBucket; 6],
    pub classified_count: u64,
    pub unclassified_count: u64,
}

impl PostflopCategoryBreakdown {
    pub fn empty() -> Self {
        Self {
            categories: [
                CategoryBucket::new(PostflopCategory::Air),
                CategoryBucket::new(PostflopCategory::Draw),
                CategoryBucket::new(PostflopCategory::Weak),
                CategoryBucket::new(PostflopCategory::Medium),
                CategoryBucket::new(PostflopCategory::Strong),
                CategoryBucket::new(PostflopCategory::Monster),
            ],
            classified_count: 0,
            unclassified_count: 0,
        }
    }

    #[inline]
    pub fn get(&self, cat: PostflopCategory) -> &CategoryBucket {
        &self.categories[cat as usize]
    }
}

// ============================================================================
// Single-Pass Cell Inspector Request & Result
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistogramSpec {
    pub basis: SizingBasis,
    /// Optional custom `[lo_bp, hi_bp)` bucket definitions; when `None`, uses defaults for `basis`.
    #[serde(default)]
    pub buckets: Option<Vec<SizingBucketDef>>,
}

impl HistogramSpec {
    pub fn default_for(basis: SizingBasis) -> Self {
        Self {
            basis,
            buckets: None,
        }
    }

    pub fn custom(basis: SizingBasis, buckets: Vec<SizingBucketDef>) -> Self {
        Self {
            basis,
            buckets: Some(buckets),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CellDistributionRequest {
    /// Which sizing histograms to populate in the same single pass.
    pub histograms: Vec<HistogramSpec>,
    /// Maximum sample `hand_uid`s retained per bucket / 13x13 cell / category (`0` = unlimited).
    pub max_sample_hands: usize,
    /// When `true` (default), sizing histograms accumulate only matched actions (e.g. all bets in CBet);
    /// when `false`, accumulates all aggressive/call decisions with a valid sizing across opportunities.
    pub histogram_actions_only: bool,
}

impl Default for CellDistributionRequest {
    fn default() -> Self {
        Self {
            histograms: vec![
                HistogramSpec::default_for(SizingBasis::AmountToPot),
                HistogramSpec::default_for(SizingBasis::AmountToInitialPot),
                HistogramSpec::default_for(SizingBasis::AmountToPrevAction),
                HistogramSpec::default_for(SizingBasis::PlPotPct),
                HistogramSpec::default_for(SizingBasis::InBB),
            ],
            max_sample_hands: 64,
            histogram_actions_only: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CellDistribution {
    pub stat_scope: StatScope,
    pub stat: StatResult,
    pub extended: ExtendedStatSummary,
    pub histograms: Vec<SizingHistogram>,
    pub matrix: Matrix13x13,
    pub categories: PostflopCategoryBreakdown,
    pub postflop_diagram: PostflopDiagram19,
}

impl CellDistribution {
    pub fn histogram(&self, basis: SizingBasis) -> Option<&SizingHistogram> {
        self.histograms.iter().find(|h| h.basis == basis)
    }
}

struct HistAcc {
    basis: SizingBasis,
    defs: Vec<SizingBucketDef>,
    /// Pre-validated sorted split edges when `defs` forms a contiguous `[0, e0), [e0, e1), ..., [e_{k-1}, inf)`
    /// partition (100% of default sizing histograms), enabling branchless O(K) index lookup.
    fast_edges: Option<Vec<i64>>,
    counts: Vec<u64>,
    opps_counts: Vec<u64>,
    ev_sums: Vec<f64>,
    net_sums: Vec<f64>,
    bp_sums: Vec<i128>,
    min_bps: Vec<i64>,
    max_bps: Vec<i64>,
    known_strengths: Vec<u64>,
    weak_counts: Vec<u64>,
    strength_counts: Vec<[u64; H2N_STRENGTH_SLOTS]>,
    next_villain_fcr: Vec<FcrCounts>,
    next_hero_fcr: Vec<FcrCounts>,
    next_hero_bx: Vec<BxCounts>,
    samples: Vec<Vec<u64>>,
    total_sized: u64,
    total_facing_opps: u64,
    allin_count: u64,
    total_bp_sum: i128,
    global_min_bp: i64,
    global_max_bp: i64,
}

impl HistAcc {
    fn new(spec: &HistogramSpec) -> Self {
        let defs = spec
            .buckets
            .clone()
            .unwrap_or_else(|| default_buckets_for_basis(spec.basis));
        let n = defs.len();
        let fast_edges = if !defs.is_empty()
            && defs[0].lo_bp == 0
            && defs.last().is_some_and(|d| d.hi_bp.is_none())
            && defs
                .windows(2)
                .all(|w| w[0].hi_bp == Some(w[1].lo_bp) && w[1].lo_bp >= w[0].lo_bp)
        {
            Some(defs[1..].iter().map(|d| d.lo_bp).collect())
        } else {
            None
        };
        Self {
            basis: spec.basis,
            defs,
            fast_edges,
            counts: vec![0; n],
            opps_counts: vec![0; n],
            ev_sums: vec![0.0; n],
            net_sums: vec![0.0; n],
            bp_sums: vec![0; n],
            min_bps: vec![i64::MAX; n],
            max_bps: vec![i64::MIN; n],
            known_strengths: vec![0; n],
            weak_counts: vec![0; n],
            strength_counts: vec![[0; H2N_STRENGTH_SLOTS]; n],
            next_villain_fcr: vec![FcrCounts::default(); n],
            next_hero_fcr: vec![FcrCounts::default(); n],
            next_hero_bx: vec![BxCounts::default(); n],
            samples: (0..n).map(|_| Vec::new()).collect(),
            total_sized: 0,
            total_facing_opps: 0,
            allin_count: 0,
            total_bp_sum: 0,
            global_min_bp: i64::MAX,
            global_max_bp: i64::MIN,
        }
    }

    #[inline(always)]
    fn locate_bucket(&self, bp: i64) -> Option<usize> {
        if let Some(ref edges) = self.fast_edges {
            if bp >= 0 {
                let mut idx = 0usize;
                for &e in edges {
                    idx += usize::from(bp >= e);
                }
                return Some(idx);
            }
            return None;
        }
        find_bucket_index(&self.defs, bp)
    }

    #[allow(clippy::too_many_arguments)]
    fn record_facing(
        &mut self,
        bp: i64,
        is_facing_allin: bool,
        matched: bool,
        hero_action: ActionKind,
        ev_node_bb: f64,
        net_bb: f64,
        strength_slot: Option<u8>,
        hand_uid: u64,
        max_samples: usize,
    ) {
        self.total_facing_opps += 1;
        self.allin_count += u64::from(is_facing_allin);
        self.total_bp_sum += bp as i128;
        self.global_min_bp = self.global_min_bp.min(bp);
        self.global_max_bp = self.global_max_bp.max(bp);

        if let Some(idx) = self.locate_bucket(bp) {
            self.opps_counts[idx] += 1;
            self.bp_sums[idx] += bp as i128;
            self.min_bps[idx] = self.min_bps[idx].min(bp);
            self.max_bps[idx] = self.max_bps[idx].max(bp);
            let fcr_code = match hero_action {
                ActionKind::Fold => Some(0u8),
                ActionKind::Call => Some(1u8),
                ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => Some(2u8),
                _ => None,
            };
            if let Some(code) = fcr_code {
                self.next_hero_fcr[idx].record(code);
            }
            if matched {
                self.total_sized += 1;
                self.counts[idx] += 1;
                self.ev_sums[idx] += ev_node_bb;
                self.net_sums[idx] += net_bb;
                if let Some(slot) = strength_slot {
                    let s = (slot as usize).min(H2N_STRENGTH_SLOTS - 1);
                    self.known_strengths[idx] += 1;
                    if is_weak_strength_slot(slot) {
                        self.weak_counts[idx] += 1;
                    }
                    self.strength_counts[idx][s] += 1;
                }
                if max_samples == 0 || self.samples[idx].len() < max_samples {
                    self.samples[idx].push(hand_uid);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        bp: i64,
        is_allin: bool,
        ev_node_bb: f64,
        net_bb: f64,
        strength_slot: Option<u8>,
        next_villain: Option<u8>,
        next_hero_fcr: Option<u8>,
        next_hero_bx: Option<u8>,
        hand_uid: u64,
        max_samples: usize,
    ) {
        self.total_sized += 1;
        self.allin_count += u64::from(is_allin);
        self.total_bp_sum += bp as i128;
        self.global_min_bp = self.global_min_bp.min(bp);
        self.global_max_bp = self.global_max_bp.max(bp);

        if let Some(idx) = self.locate_bucket(bp) {
            self.counts[idx] += 1;
            self.ev_sums[idx] += ev_node_bb;
            self.net_sums[idx] += net_bb;
            self.bp_sums[idx] += bp as i128;
            self.min_bps[idx] = self.min_bps[idx].min(bp);
            self.max_bps[idx] = self.max_bps[idx].max(bp);
            if let Some(slot) = strength_slot {
                let s = (slot as usize).min(H2N_STRENGTH_SLOTS - 1);
                self.known_strengths[idx] += 1;
                if is_weak_strength_slot(slot) {
                    self.weak_counts[idx] += 1;
                }
                self.strength_counts[idx][s] += 1;
            }
            if let Some(v) = next_villain {
                self.next_villain_fcr[idx].record(v);
            }
            if let Some(hf) = next_hero_fcr {
                self.next_hero_fcr[idx].record(hf);
            }
            if let Some(hb) = next_hero_bx {
                self.next_hero_bx[idx].record(hb);
            }
            if max_samples == 0 || self.samples[idx].len() < max_samples {
                self.samples[idx].push(hand_uid);
            }
        }
    }

    fn merge(&mut self, other: &Self, max_samples: usize) {
        self.total_sized += other.total_sized;
        self.total_facing_opps += other.total_facing_opps;
        self.allin_count += other.allin_count;
        self.total_bp_sum += other.total_bp_sum;
        self.global_min_bp = self.global_min_bp.min(other.global_min_bp);
        self.global_max_bp = self.global_max_bp.max(other.global_max_bp);
        for idx in 0..self.counts.len() {
            self.counts[idx] += other.counts[idx];
            self.opps_counts[idx] += other.opps_counts[idx];
            self.ev_sums[idx] += other.ev_sums[idx];
            self.net_sums[idx] += other.net_sums[idx];
            self.bp_sums[idx] += other.bp_sums[idx];
            self.min_bps[idx] = self.min_bps[idx].min(other.min_bps[idx]);
            self.max_bps[idx] = self.max_bps[idx].max(other.max_bps[idx]);
            self.known_strengths[idx] += other.known_strengths[idx];
            self.weak_counts[idx] += other.weak_counts[idx];
            for s in 0..H2N_STRENGTH_SLOTS {
                self.strength_counts[idx][s] += other.strength_counts[idx][s];
            }
            self.next_villain_fcr[idx].merge(other.next_villain_fcr[idx]);
            self.next_hero_fcr[idx].merge(other.next_hero_fcr[idx]);
            self.next_hero_bx[idx].merge(other.next_hero_bx[idx]);
            if max_samples == 0 {
                self.samples[idx].extend_from_slice(&other.samples[idx]);
            } else if self.samples[idx].len() < max_samples {
                let take = max_samples - self.samples[idx].len();
                self.samples[idx].extend(other.samples[idx].iter().copied().take(take));
            }
        }
    }

    fn finish(self, total_opps: u64, is_facing_bet: bool) -> SizingHistogram {
        let total = self.total_sized;
        let denom_global = if is_facing_bet { self.total_facing_opps } else { total };
        let buckets = self
            .defs
            .into_iter()
            .enumerate()
            .map(|(idx, def)| {
                let c = self.counts[idx];
                let o = if is_facing_bet { self.opps_counts[idx] } else { 0 };
                let action_pct = if is_facing_bet && o > 0 {
                    Some((c as f64) * 100.0 / (o as f64))
                } else {
                    None
                };
                let bp_denom = if is_facing_bet { o } else { c };
                let min_v = self.min_bps[idx];
                let max_v = self.max_bps[idx];
                SizingBucket {
                    index: idx,
                    label: def.label,
                    lo_bp: def.lo_bp,
                    hi_bp: def.hi_bp,
                    count: c,
                    opps: o,
                    action_pct,
                    share_of_street: if is_facing_bet {
                        if self.total_facing_opps > 0 {
                            Some((o as f64) * 100.0 / (self.total_facing_opps as f64))
                        } else {
                            None
                        }
                    } else if total > 0 {
                        Some((c as f64) * 100.0 / (total as f64))
                    } else {
                        None
                    },
                    share_of_opps: if is_facing_bet {
                        action_pct
                    } else if total_opps > 0 {
                        Some((c as f64) * 100.0 / (total_opps as f64))
                    } else {
                        None
                    },
                    ev_from_node_bb_sum: self.ev_sums[idx],
                    net_bb_sum: self.net_sums[idx],
                    mean_size_bp: if bp_denom > 0 {
                        Some((self.bp_sums[idx] as f64) / (bp_denom as f64))
                    } else {
                        None
                    },
                    min_size_bp: (min_v <= max_v).then_some(min_v),
                    max_size_bp: (min_v <= max_v).then_some(max_v),
                    known_strength_count: self.known_strengths[idx],
                    weak_count: self.weak_counts[idx],
                    strength_counts: self.strength_counts[idx],
                    next_villain_fcr: self.next_villain_fcr[idx],
                    next_hero_fcr: self.next_hero_fcr[idx],
                    next_hero_bx: self.next_hero_bx[idx],
                    sample_hand_uids: self.samples[idx].clone(),
                }
            })
            .collect();

        SizingHistogram {
            basis: self.basis,
            is_facing_bet,
            total_sized_actions: total,
            total_opps: if is_facing_bet { self.total_facing_opps } else { total_opps },
            allin_count: self.allin_count,
            mean_size_bp: if denom_global > 0 {
                Some((self.total_bp_sum as f64) / (denom_global as f64))
            } else {
                None
            },
            min_size_bp: (self.global_min_bp <= self.global_max_bp).then_some(self.global_min_bp),
            max_size_bp: (self.global_min_bp <= self.global_max_bp).then_some(self.global_max_bp),
            buckets,
        }
    }
}

/// Resolve postflop 6-category strength for a hand at `street` using O(1) `unpack_postflop_category`
/// with automatic on-the-fly fallback if `enrich_hand` wasn't run during ingest.
#[inline]
pub(crate) fn resolve_postflop_category(
    hand: &HandRec,
    player: &PlayerHandRec,
    street: Street,
) -> Option<PostflopCategory> {
    let raw = match street {
        Street::Flop => player.flop_hand_class,
        Street::Turn => player.turn_hand_class,
        Street::River => player.river_hand_class,
        _ => return None,
    };
    if raw != 0 {
        return unpack_postflop_category(raw);
    }
    let need = match street {
        Street::Flop => 3usize,
        Street::Turn => 4usize,
        Street::River => 5usize,
        _ => return None,
    };
    let hl = (player.hole_len as usize).min(6);
    let need_hole = GameType::from_u8(hand.game_type).hole_card_count() as usize;
    if hl >= need_hole && (hand.board_lens[0] as usize) >= need {
        let mut hole = [Card::NONE; 6];
        for i in 0..hl {
            hole[i] = Card(player.hole_cards[i]);
        }
        let mut board = [Card::NONE; 5];
        for i in 0..need {
            board[i] = Card(hand.boards[i]);
        }
        return classify_hand(&hole[..hl], &board[..need]).map(|f| f.category);
    }
    None
}

/// Returns `true` iff `stat_id` is an expression that directly forwards a single underlying stat's
/// `Value(...)` without arithmetic inversion/transformation (safe to unwrap into that stat's distributions).
pub fn is_identity_value_expr(stat_id: &str, registry: &StatRegistry) -> bool {
    let mut cur = stat_id.to_string();
    let mut depth = 0usize;
    while depth < 16 {
        match registry.get(&cur) {
            Some(StatDef::Plain(_)) => return depth > 0,
            Some(StatDef::Expression(e)) => match e.ast() {
                Ok(crate::vm::ExprAst::Value(inner)) => {
                    cur = inner;
                    depth += 1;
                }
                _ => return false,
            },
            None => return false,
        }
    }
    false
}

/// Checks recursively whether `pred` references `Pred::Pfr` or `Pred::Vpip`/`Pred::VpipH2n`.
fn pred_contains_pfr(p: &crate::vm::Pred) -> bool {
    use crate::vm::Pred;
    match p {
        Pred::Pfr => true,
        Pred::And(xs) | Pred::Or(xs) => xs.iter().any(pred_contains_pfr),
        _ => false,
    }
}

fn pred_contains_vpip(p: &crate::vm::Pred) -> bool {
    use crate::vm::Pred;
    match p {
        Pred::Vpip | Pred::VpipH2n => true,
        Pred::And(xs) | Pred::Or(xs) => xs.iter().any(pred_contains_vpip),
        _ => false,
    }
}

/// Selects the representative Hero decision index for `StatScope::Hand` stats (e.g. `PFR` → first preflop raise,
/// `VPIP` → first preflop voluntary call/raise, fallback → first decision) so histograms & drilldown agree.
pub(crate) fn select_hand_scope_decision_idx(
    def: &PlainStatDef,
    scratch: &HandScratch,
) -> Option<usize> {
    if scratch.decisions.is_empty() {
        return None;
    }
    if pred_contains_pfr(&def.act) || def.id.eq_ignore_ascii_case("PFR") {
        if let Some(i) = scratch.decisions.iter().position(|d| {
            d.street == Street::Preflop
                && matches!(d.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
        }) {
            return Some(i);
        }
    } else if pred_contains_vpip(&def.act) || def.id.eq_ignore_ascii_case("VPIP") {
        if let Some(i) = scratch.decisions.iter().position(|d| {
            d.street == Street::Preflop
                && matches!(
                    d.action,
                    ActionKind::Call | ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn
                )
        }) {
            return Some(i);
        }
    }
    Some(0)
}

/// Collects the action bitmask constrained by `pred` (returns `None` if action is unconstrained).
fn collect_act_action_mask(pred: &crate::vm::Pred) -> Option<crate::vm::ActionMask> {
    use crate::vm::{ActionMask, Pred};
    match pred {
        Pred::ActionIs(m) => Some(*m),
        Pred::Pfr => Some(ActionMask::BET_OR_RAISE),
        Pred::Not(inner) => match inner.as_ref() {
            Pred::ActionIs(m) => Some(ActionMask(ActionMask::ANY.0 & !m.0)),
            _ => None,
        },
        Pred::And(items) => {
            let mut acc: Option<u8> = None;
            for item in items {
                if let Some(m) = collect_act_action_mask(item) {
                    acc = Some(acc.map_or(m.0, |a| a & m.0));
                }
            }
            acc.map(ActionMask)
        }
        Pred::Or(items) => {
            if items.is_empty() {
                return None;
            }
            let mut acc = 0u8;
            for item in items {
                let m = collect_act_action_mask(item)?;
                acc |= m.0;
            }
            Some(ActionMask(acc))
        }
        _ => None,
    }
}

/// Deterministic predicate-driven selection between Hero's own sizing histogram vs Villain's facing-bet histogram.
/// Aggressive-only stats (Bet/Raise) NEVER flip to a facing-bet histogram even when `actions == 0`.
fn stat_uses_facing_histogram(
    def: &PlainStatDef,
    hists: &[HistAcc],
    facing_hists: &[HistAcc],
    total_opps: u64,
) -> bool {
    use crate::vm::ActionMask;
    let has_facing = facing_hists.iter().any(|h| h.total_facing_opps > 0);
    if !has_facing {
        return false;
    }
    if let Some(mask) = collect_act_action_mask(&def.act) {
        let has_aggr = (mask.0 & ActionMask::BET_OR_RAISE.0) != 0;
        let has_passive =
            (mask.0 & (ActionMask::FOLD.0 | ActionMask::CALL.0 | ActionMask::CHECK.0)) != 0;
        if has_aggr && !has_passive {
            return false;
        }
        if has_passive && !has_aggr {
            return true;
        }
        if has_passive && has_aggr {
            // Defense stats facing a bet (e.g. Call+Raise vs CBet): use facing bet histogram when
            // facing opps cover the decision opportunities; otherwise prefer own sizing if present.
            if total_opps > 0
                && facing_hists
                    .iter()
                    .any(|h| h.total_facing_opps == total_opps)
            {
                return true;
            }
        }
    }
    hists.iter().all(|h| h.total_sized == 0)
}

/// Optional inline drilldown collection piggybacked onto `compute_cell_distribution`'s single parallel pass.
/// Eliminates the entire second full-DB scan when clicking any stat cell without secondary sub-filters!
#[derive(Clone, Debug)]
pub struct InlineDrilldownSpec {
    pub set: HandSet,
    pub only_with_hole_cards: bool,
    pub sizing_basis: SizingBasis,
    pub is_facing_bet: Option<bool>,
    pub limit: usize,
    pub offset: usize,
}

const MAX_UNBOUNDED_INLINE_DD_CAP: usize = 50_000;

impl InlineDrilldownSpec {
    #[inline]
    fn retain_cap(&self) -> usize {
        if self.limit == 0 {
            self.offset.saturating_add(MAX_UNBOUNDED_INLINE_DD_CAP)
        } else {
            self.offset.saturating_add(self.limit)
        }
    }
}

/// Execute single-pass cell inspector distribution computation (summary + sizing histograms + 13x13 matrix + 6 categories).
pub fn compute_cell_distribution(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_id: &str,
    req: &CellDistributionRequest,
) -> Result<CellDistribution> {
    let (dist, _) =
        compute_cell_distribution_with_hands_cancellable(db, registry, subject, query, stat_id, req, None, &|| false)?;
    Ok(dist)
}

/// Cooperatively cancellable variant of [`compute_cell_distribution`].
pub fn compute_cell_distribution_cancellable<F>(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_id: &str,
    req: &CellDistributionRequest,
    is_cancelled: &F,
) -> Result<CellDistribution>
where
    F: Fn() -> bool + Sync,
{
    let (dist, _) =
        compute_cell_distribution_with_hands_cancellable(db, registry, subject, query, stat_id, req, None, is_cancelled)?;
    Ok(dist)
}

/// Execute single-pass cell inspector distribution computation AND optionally collect the exact newest
/// page of `DrilldownEntry` hands in the SAME parallel pass (zero 2nd DB scan!).
pub fn compute_cell_distribution_with_hands(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_id: &str,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
) -> Result<(CellDistribution, Option<HandDrilldownResult>)> {
    compute_cell_distribution_with_hands_cancellable(
        db,
        registry,
        subject,
        query,
        stat_id,
        req,
        inline_dd,
        &|| false,
    )
}

/// Cooperatively cancellable variant of [`compute_cell_distribution_with_hands`].
#[allow(clippy::too_many_arguments)]
pub fn compute_cell_distribution_with_hands_cancellable<F>(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_id: &str,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    is_cancelled: &F,
) -> Result<(CellDistribution, Option<HandDrilldownResult>)>
where
    F: Fn() -> bool + Sync,
{
    compute_cell_distribution_with_hands_and_cache(
        db, registry, subject, query, stat_id, req, inline_dd, is_cancelled, None,
    )
}

/// Inspect a stat with optional reuse of a single player's decoded hand histories.
#[allow(clippy::too_many_arguments)]
pub fn compute_cell_distribution_with_hands_and_cache<F>(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_id: &str,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    is_cancelled: &F,
    cache: Option<&PlayerEventCache>,
) -> Result<(CellDistribution, Option<HandDrilldownResult>)>
where
    F: Fn() -> bool + Sync,
{
    if is_cancelled() {
        return Err(StatsError::Cancelled);
    }
    let def = registry
        .get(stat_id)
        .ok_or_else(|| StatsError::UnknownStat(stat_id.to_string()))?;

    let plain_def: PlainStatDef = match def {
        StatDef::Plain(p) => p.clone(),
        StatDef::Expression(e) => {
            let deps = registry.resolve_plain_dependencies(&e.id)?;
            if deps.len() == 1 && is_identity_value_expr(stat_id, registry) {
                // Direct single-dependency identity wrapper (`Value(X)`):
                // inspect `X` and preserve its exact raw `actions`/`opps`/EV/extended totals!
                let primary = &deps[0];
                let (mut dist, mut dd_opt) = compute_plain_cell_distribution_with_hands_and_cache(
                    db,
                    subject,
                    query,
                    registry
                        .get_plain(primary)
                        .ok_or_else(|| StatsError::UnknownStat(primary.clone()))?,
                    req,
                    inline_dd,
                    is_cancelled,
                    cache,
                )?;
                dist.stat.id = e.id.clone();
                if let Some(ref mut dd) = dd_opt {
                    dd.stat_id = e.id.clone();
                }
                return Ok((dist, dd_opt));
            }
            // Transformed or composite multi-stat expression (e.g. `100 - Value(Fold)`, cluster argmin, Barr Index):
            // NEVER fabricate a fake 13x13 matrix or sizing histogram from a wrapped/first dependency!
            let expr_map = StatEngine::compute_cancellable_with_cache(
                db, registry, subject, query, &[stat_id], is_cancelled, cache,
            )?;
            let stat = expr_map
                .get(stat_id)
                .cloned()
                .unwrap_or_else(|| StatResult::from_expression(e.id.clone(), None));
            let empty_dd = inline_dd.map(|spec| HandDrilldownResult {
                stat_id: stat_id.to_string(),
                set: spec.set,
                minus_stat_id: None,
                resolved_dependency_stats: deps,
                total_count: 0,
                total_is_lower_bound: false,
                limit: spec.limit,
                offset: spec.offset,
                hands: Vec::new(),
            });
            return Ok((
                CellDistribution {
                    stat_scope: StatScope::Hand,
                    stat,
                    extended: Default::default(),
                    histograms: Vec::new(),
                    matrix: Matrix13x13::empty(),
                    categories: PostflopCategoryBreakdown::empty(),
                    postflop_diagram: PostflopDiagram19::empty(),
                },
                empty_dd,
            ));
        }
    };

    compute_plain_cell_distribution_with_hands_and_cache(
        db,
        subject,
        query,
        &plain_def,
        req,
        inline_dd,
        is_cancelled,
        cache,
    )
}

#[inline]
fn dd_sort_key(e: &DrilldownEntry) -> (Reverse<i64>, Reverse<u64>, u64, u8) {
    (Reverse(e.timestamp_utc), Reverse(e.hand_uid), e.player_id, e.seat_idx)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum FacingHistMode {
    AlwaysTrack,
    NeverNeeded,
    SpeculativeSkip,
}

fn determine_facing_hist_mode(
    def: &PlainStatDef,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
) -> FacingHistMode {
    if inline_dd.is_some_and(|d| d.is_facing_bet == Some(true)) {
        return FacingHistMode::AlwaysTrack;
    }
    if let Some(mask) = collect_act_action_mask(&def.act) {
        let has_aggr = (mask.0 & ActionMask::BET_OR_RAISE.0) != 0;
        let has_passive =
            (mask.0 & (ActionMask::FOLD.0 | ActionMask::CALL.0 | ActionMask::CHECK.0)) != 0;
        if has_aggr && !has_passive {
            return FacingHistMode::NeverNeeded;
        }
        return FacingHistMode::AlwaysTrack;
    }
    if req.histogram_actions_only {
        FacingHistMode::SpeculativeSkip
    } else {
        FacingHistMode::AlwaysTrack
    }
}

#[derive(Copy, Clone)]
struct HandHotRule {
    req_opp_tags: u16,
    req_act_tags: u16,
    rep_pref_pfr: bool,
    rep_pref_vpip: bool,
    cold_vpip_exact: bool,
}

#[derive(Copy, Clone)]
struct SingleDecHotRule {
    allowed_pos_mask: [[u16; 2]; 4],
    req_dec_tags: u128,
    min_nonfold_toks: u8,
    max_nonfold_toks: u8,
    req_act_mask: u8,
    req_act_tags: u128,
}

impl SingleDecHotRule {
    fn try_extract(
        batch: &CompiledBatch,
        def: &PlainStatDef,
        global_filter: &crate::query::CompiledFilter,
        has_overlays: bool,
    ) -> Option<Self> {
        if batch.stats.len() != 1
            || def.scope == StatScope::Hand
            || def.every_decision
            || has_overlays
            || batch.needs_hole_cards
            || !batch.sidecar_all_dec_tag_exact
            || global_filter.has_decision_stack_filter()
            || batch.stats[0].per_stat_filter.is_some()
            || !matches!(def.value_mode, StatValueMode::Frequency | StatValueMode::Count)
        {
            return None;
        }
        let mut allowed_pos_mask = [[0u16; 2]; 4];
        let mut shared_rule: Option<(u128, u8, u8, u8, u128)> = None;
        for st in 0..4usize {
            for f in 0..2usize {
                for pos in 0..16usize {
                    let b = &batch.street_pos_hot[st][f][pos];
                    if b.is_empty {
                        continue;
                    }
                    if !b.field_indices.is_empty()
                        || !b.mul_cmp_indices.is_empty()
                        || b.unbanded_lines.len() != 1
                    {
                        return None;
                    }
                    let ls = &b.unbanded_lines[0];
                    if ls.req_line_id != u16::MAX || ls.req_curr_line_id != u16::MAX {
                        return None;
                    }
                    let tup = if ls.groups.len() == 1 && ls.fallback.is_empty() {
                        let g = &ls.groups[0];
                        if g.fast_cmp.is_some() || g.members_len != 1 {
                            return None;
                        }
                        let m = batch.group_members_arena.get(g.members_start as usize)?;
                        if !m.exact_act || m.act_band.is_some() {
                            return None;
                        }
                        (
                            g.req_dec_tags,
                            g.min_nonfold_toks,
                            g.max_nonfold_toks,
                            m.req_act_mask,
                            m.req_act_tags,
                        )
                    } else if ls.groups.is_empty() && ls.fallback.len() == 1 {
                        let h = &ls.fallback[0];
                        if (h.flags & (HOT_EXACT_OPP | HOT_EXACT_ACT))
                            != (HOT_EXACT_OPP | HOT_EXACT_ACT)
                            || h.fast_cmp.is_some()
                            || h.act_band.is_some()
                        {
                            return None;
                        }
                        (
                            h.req_dec_tags,
                            h.min_nonfold_toks,
                            h.max_nonfold_toks,
                            h.req_act_mask,
                            h.req_act_tags,
                        )
                    } else {
                        return None;
                    };
                    match shared_rule {
                        None => shared_rule = Some(tup),
                        Some(prev) if prev == tup => {}
                        Some(_) => return None,
                    }
                    allowed_pos_mask[st][f] |= 1u16 << pos;
                }
            }
        }
        let (req_dec_tags, min_nonfold_toks, max_nonfold_toks, req_act_mask, req_act_tags) =
            shared_rule?;
        Some(Self {
            allowed_pos_mask,
            req_dec_tags,
            min_nonfold_toks,
            max_nonfold_toks,
            req_act_mask,
            req_act_tags,
        })
    }

    #[inline(always)]
    fn eval_hot_dec(&self, dh: &HotDecRec, allin_mode: AllInMode) -> (bool, bool) {
        let st = dh.street_u8() as usize;
        let f = usize::from(dh.facing_bet());
        let pos_bit = 1u16 << (dh.hero_pos & 15);
        if st >= 4 || (self.allowed_pos_mask[st][f] & pos_bit) == 0 {
            return (false, false);
        }
        let tok_nf = dh.tok_nf;
        if tok_nf < self.min_nonfold_toks || tok_nf > self.max_nonfold_toks {
            return (false, false);
        }
        let dec_tags = dh.dec_tags(allin_mode);
        if (dec_tags & self.req_dec_tags) != self.req_dec_tags {
            return (false, false);
        }
        let act_bit = ActionMask::from_action(dh.action()).0;
        let act_ok = (self.req_act_mask == 0 || (act_bit & self.req_act_mask) != 0)
            && (dec_tags & self.req_act_tags) == self.req_act_tags;
        (true, act_ok)
    }
}

#[derive(Copy, Clone)]
struct DistFastCtx {
    track_facing: bool,
    hand_rule: Option<HandHotRule>,
    dec_rule: Option<SingleDecHotRule>,
    dec_matched_need_lines: bool,
    probe_num: bool,
    probe_sidecar: bool,
}

impl DistFastCtx {
    fn build(
        db: &Database,
        def: &PlainStatDef,
        batch: &CompiledBatch,
        global_filter: &crate::query::CompiledFilter,
        req: &CellDistributionRequest,
        inline_dd: Option<&InlineDrilldownSpec>,
        has_overlays: bool,
        track_facing: bool,
    ) -> Self {
        let hand_rule = if def.scope == StatScope::Hand
            && batch.hand_hot.len() == 1
            && (batch.hand_hot[0].flags & 0x0F) == 0x03
            && !global_filter.has_any_stack_filter
            && batch.stats[0].per_stat_filter.is_none()
            && !track_facing
            && req.histogram_actions_only
            && inline_dd.is_none_or(|d| d.set == HandSet::Action)
        {
            let hh = batch.hand_hot[0];
            Some(HandHotRule {
                req_opp_tags: hh.req_opp_tags,
                req_act_tags: hh.req_act_tags,
                rep_pref_pfr: pred_contains_pfr(&def.act) || def.id.eq_ignore_ascii_case("PFR"),
                rep_pref_vpip: pred_contains_vpip(&def.act) || def.id.eq_ignore_ascii_case("VPIP"),
                cold_vpip_exact: def.opp == Pred::ActedPre && def.act == Pred::Vpip,
            })
        } else {
            None
        };
        let dec_rule = SingleDecHotRule::try_extract(batch, def, global_filter, has_overlays);
        let probe_sidecar = !has_overlays
            && (hand_rule.is_some() || dec_rule.is_some())
            && db
                .segments()
                .iter()
                .any(|s| s.dir().join(DECISIONS_HOT_FILENAME).exists());
        let has_lines = probe_sidecar
            && dec_rule.is_some()
            && db
                .segments()
                .iter()
                .any(|s| s.dir().join(DECISIONS_LINES_FILENAME).exists());
        let probe_num = has_lines
            && db
                .segments()
                .iter()
                .any(|s| s.dir().join(DECISIONS_NUM_FILENAME).exists());
        let lean_4basis_ok = !track_facing
            && req.histograms.iter().all(|h| h.basis != SizingBasis::InBB)
            && inline_dd.is_none_or(|d| {
                d.sizing_basis != SizingBasis::InBB && d.is_facing_bet != Some(true)
            });
        let dec_matched_need_lines = has_lines && (probe_num || lean_4basis_ok);
        Self {
            track_facing,
            hand_rule,
            dec_rule,
            dec_matched_need_lines,
            probe_num,
            probe_sidecar,
        }
    }

    #[inline]
    fn open_sidecar(&self, seg: &SegmentReader) -> Option<SegmentDecisionsSidecar> {
        if !self.probe_sidecar {
            return None;
        }
        let need_ev = self.dec_rule.is_some();
        if self.dec_matched_need_lines {
            if self.probe_num {
                if let Some(sc) = SegmentDecisionsSidecar::open(seg, true, true, true) {
                    return Some(sc);
                }
            }
            if let Some(sc) = SegmentDecisionsSidecar::open(seg, true, true, false) {
                return Some(sc);
            }
        }
        SegmentDecisionsSidecar::open(seg, need_ev, false, false)
    }
}

const DIST_DBOOL_FACING_ALLIN: u32 = 1 << 23;
const DIST_DBOOL_FACING_AGGR_IS_RAISE: u32 = 1 << 27;

/// Bit-exact integer `SizingBasis::measure_bp` directly from `HotDecNumRec` (`decisions_num.bin`),
/// matching `DecisionCtx::size_*_bp` with ZERO `events.zst` decompression.
#[inline]
fn measure_bp_from_dec_num(
    basis: SizingBasis,
    dn: &HotDecNumRec,
    street: Street,
    act: ActionKind,
    bb_units: Units,
) -> Option<i64> {
    let eff = if dn.effective_amount > 0 {
        dn.effective_amount
    } else {
        dn.amount
    };
    match basis {
        SizingBasis::AmountToPot => ratio_bp(eff, dn.pot_before),
        SizingBasis::AmountToInitialPot => {
            let denom = if dn.street_initial_pot > 0 {
                dn.street_initial_pot
            } else if street == Street::Preflop {
                dn.pot_before
            } else {
                0
            };
            ratio_bp(eff, denom)
        }
        SizingBasis::AmountToPrevAction => {
            if dn.facing_bet_before > 0 {
                let denom = if street == Street::Preflop && dn.n_bets == 0 {
                    dn.facing_bet_before.max(bb_units)
                } else {
                    dn.facing_bet_before
                };
                ratio_bp(dn.total_street_bet, denom)
            } else if street == Street::Preflop {
                ratio_bp(dn.total_street_bet, bb_units)
            } else {
                None
            }
        }
        SizingBasis::PlPotPct => {
            if matches!(act, ActionKind::Raise) && dn.facing_bet_before > 0 {
                let hero_street_before = (dn.total_street_bet - dn.amount).max(0);
                let eff_new_bet = hero_street_before + eff;
                let raise_inc = (eff_new_bet - dn.facing_bet_before).max(0);
                let pot_after_call = dn.pot_before + dn.to_call;
                ratio_bp(raise_inc, pot_after_call)
            } else {
                ratio_bp(eff, dn.pot_before)
            }
        }
        SizingBasis::InBB => {
            let amt = if dn.total_street_bet > 0 {
                dn.total_street_bet
            } else {
                eff
            };
            ratio_bp(amt, bb_units)
        }
    }
}

/// Bit-exact integer `SizingBasis::measure_facing_bp` directly from `HotDecNumRec`,
/// matching `DecisionCtx::facing_size_*_bp` with ZERO `events.zst` decompression.
#[inline]
fn measure_facing_bp_from_dec_num(
    basis: SizingBasis,
    dn: &HotDecNumRec,
    facing_aggr_is_raise: bool,
    street: Street,
    bb_units: Units,
) -> Option<i64> {
    match basis {
        SizingBasis::AmountToPot => {
            if dn.facing_aggr_bet_eff > 0 && dn.facing_aggr_pot_before > 0 {
                ratio_bp(dn.facing_aggr_bet_eff, dn.facing_aggr_pot_before)
            } else {
                None
            }
        }
        SizingBasis::AmountToInitialPot => {
            let denom = if dn.street_initial_pot > 0 {
                dn.street_initial_pot
            } else if street == Street::Preflop {
                dn.facing_aggr_pot_before
            } else {
                0
            };
            if dn.facing_aggr_bet_eff > 0 && denom > 0 {
                ratio_bp(dn.facing_aggr_bet_eff, denom)
            } else {
                None
            }
        }
        SizingBasis::AmountToPrevAction => {
            let num = if dn.facing_aggr_total_bet > 0 {
                dn.facing_aggr_total_bet
            } else {
                dn.facing_bet_before
            };
            if num <= 0 {
                return None;
            }
            if dn.facing_aggr_prev_bet > 0 {
                let denom = if street == Street::Preflop && dn.facing_aggr_prev_bet < bb_units {
                    bb_units
                } else {
                    dn.facing_aggr_prev_bet
                };
                ratio_bp(num, denom)
            } else if street == Street::Preflop {
                ratio_bp(num, bb_units)
            } else {
                None
            }
        }
        SizingBasis::PlPotPct => {
            if dn.facing_aggr_bet_eff <= 0 || dn.facing_aggr_pot_before <= 0 {
                return None;
            }
            if facing_aggr_is_raise && dn.facing_aggr_prev_bet > 0 {
                let eff_new = if dn.facing_aggr_eff_new_bet > 0 {
                    dn.facing_aggr_eff_new_bet
                } else if dn.facing_aggr_total_bet > 0 {
                    dn.facing_aggr_total_bet
                } else {
                    dn.facing_bet_before
                };
                let raise_inc = (eff_new - dn.facing_aggr_prev_bet).max(0);
                let pot_after_call = dn.facing_aggr_pot_before + dn.facing_aggr_to_call;
                ratio_bp(raise_inc, pot_after_call)
            } else {
                ratio_bp(dn.facing_aggr_bet_eff, dn.facing_aggr_pot_before)
            }
        }
        SizingBasis::InBB => {
            let num = if dn.facing_aggr_total_bet > 0 {
                dn.facing_aggr_total_bet
            } else {
                dn.facing_bet_before
            };
            if num > 0 {
                ratio_bp(num, bb_units)
            } else {
                None
            }
        }
    }
}

/// Bit-exact `scan_next_actions` equivalent reading `CompactLineToken` slices from
/// `decisions_lines.bin` v2 (which includes `TOK_IS_FOLD` tokens). Returns `None` if an
/// uncanonicalized opponent `ActionKind::AllIn` requires `total_street_bet` comparison or
/// if the token slice fails sanity validation (caller cleanly falls back to `events.zst`).
#[inline]
fn scan_next_actions_from_lines(
    meta: &HandLineMeta,
    line_tokens: &[CompactLineToken],
    cur_st: usize,
    tok_idx: usize,
    hero_seat: u8,
    hero_act: ActionKind,
) -> Option<(Option<u8>, Option<u8>, Option<u8>)> {
    if cur_st >= 4 {
        return None;
    }
    let mut cur_off = meta.tok_start as usize;
    for s in 0..cur_st {
        cur_off = cur_off.checked_add(meta.st_tok_lens[s] as usize)?;
    }
    let cur_len = meta.st_tok_lens[cur_st] as usize;
    let cur_end = cur_off.checked_add(cur_len)?;
    let cur_toks = line_tokens.get(cur_off..cur_end)?;
    let hero_tok = cur_toks.get(tok_idx)?;
    if hero_tok.actor_seat != hero_seat || hero_tok.action != hero_act as u8 {
        return None;
    }

    let hero_aggr = matches!(hero_act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn);
    let mut villain_resp: Option<u8> = None;
    if hero_aggr {
        for tok in &cur_toks[tok_idx + 1..] {
            if tok.actor_seat == hero_seat {
                continue;
            }
            match ActionKind::from_u8(tok.action) {
                ActionKind::Raise => {
                    villain_resp = Some(2);
                }
                ActionKind::AllIn => {
                    if villain_resp != Some(2) {
                        // Uncanonicalized `ActionKind::AllIn` requires `total_street_bet` check.
                        return None;
                    }
                }
                ActionKind::Call => {
                    if villain_resp != Some(2) {
                        villain_resp = Some(1);
                    }
                }
                ActionKind::Fold => {
                    if villain_resp.is_none() {
                        villain_resp = Some(0);
                    }
                }
                _ => {}
            }
        }
    }

    let mut hero_next_fcr: Option<u8> = None;
    let mut hero_next_bx: Option<u8> = None;
    let next_st = cur_st + 1;
    if next_st <= 3 {
        let next_len = meta.st_tok_lens[next_st] as usize;
        if next_len > 0 {
            let next_end = cur_end.checked_add(next_len)?;
            let next_toks = line_tokens.get(cur_end..next_end)?;
            let mut facing_bet_next = false;
            for tok in next_toks {
                let tact = ActionKind::from_u8(tok.action);
                if !tact.is_decision() {
                    continue;
                }
                if tok.actor_seat == hero_seat {
                    if facing_bet_next {
                        hero_next_fcr = match tact {
                            ActionKind::Fold => Some(0),
                            ActionKind::Call => Some(1),
                            ActionKind::Raise | ActionKind::Bet | ActionKind::AllIn => Some(2),
                            _ => None,
                        };
                    } else {
                        hero_next_bx = match tact {
                            ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => Some(0),
                            ActionKind::Check => Some(1),
                            _ => None,
                        };
                    }
                    break;
                } else if matches!(tact, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn) {
                    facing_bet_next = true;
                }
            }
        }
    }

    Some((villain_resp, hero_next_fcr, hero_next_bx))
}

#[inline]
fn select_hot_hand_scope_decision<'a>(
    rule: &HandHotRule,
    decs: &'a [HotDecRec],
) -> Option<&'a HotDecRec> {
    if decs.is_empty() {
        return None;
    }
    if rule.rep_pref_pfr {
        if let Some(d) = decs.iter().find(|d| {
            d.street_u8() == 0
                && matches!(
                    d.action(),
                    ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn
                )
        }) {
            return Some(d);
        }
    } else if rule.rep_pref_vpip {
        if let Some(d) = decs.iter().find(|d| {
            d.street_u8() == 0
                && matches!(
                    d.action(),
                    ActionKind::Call | ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn
                )
        }) {
            return Some(d);
        }
    }
    Some(&decs[0])
}

/// Zero-replay / zero-Zstd pre-evaluation of a prechecked `(hand, player)` seat via
/// `decisions_hot.bin` (+ `decisions_ev.bin` v2 + `decisions_lines.bin` v2) or
/// `exact_preflop_flags_without_replay`.
/// Returns `true` if the seat is 100% handled (non-opp skipped, miss or matched seat fully
/// accumulated into `state`); returns `false` if full `events.zst` replay is required.
#[inline]
#[allow(clippy::too_many_arguments)]
fn try_eval_dist_without_replay(
    seg_id: u32,
    hand: &HandRec,
    player: &PlayerHandRec,
    def: &PlainStatDef,
    replay_opts: ReplayOpts,
    fast: &DistFastCtx,
    sidecar: Option<&SegmentDecisionsSidecar>,
    allin_mode: AllInMode,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    state: &mut DistState,
) -> bool {
    if let Some(ref hrule) = fast.hand_rule {
        // 1. Lean/Full `decisions_hot.bin` zero-replay path for Hand-scope stats (`VPIP`, `PFR`, etc.)
        if let Some(sc) = sidecar {
            let h_idx = player.hand_local_idx as usize;
            let offsets = sc.hand_seat_offsets();
            if h_idx + 1 < offsets.len() {
                let s_start = offsets[h_idx] as usize;
                let s_end = offsets[h_idx + 1] as usize;
                let seats = sc.seats_hot();
                if s_end <= seats.len() {
                    if let Some(seat) = seats[s_start..s_end]
                        .iter()
                        .find(|s| s.seat_idx == player.seat_idx)
                    {
                        if (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) == 0 {
                            let htags = seat.hand_tags;
                            if (htags & hrule.req_opp_tags) != hrule.req_opp_tags {
                                return true; // Definite non-opp (e.g. BB walk)!
                            }
                            if (htags & hrule.req_act_tags) != hrule.req_act_tags {
                                // Opp matched, action NOT matched (e.g. `!VPIP`): check saw_flop/turn/river!
                                let saw_flop = (htags & HTAG_SAW_FLOP) != 0;
                                let (exact_saw_turn, exact_saw_river) = if (player.hole_len >= 2
                                    || player.turn_hand_class != 0
                                    || player.river_hand_class != 0)
                                    && saw_flop
                                    && hand.board_lens[0] >= 4
                                {
                                        if (player.preflop_flags & pf_flags::SAW_RIVER) != 0
                                            && hand.board_lens[0] >= 5
                                        {
                                            (true, true)
                                        } else if (player.preflop_flags & pf_flags::SAW_TURN) != 0
                                            && hand.board_lens[0] < 5
                                        {
                                            (true, false)
                                        } else {
                                            return false; // Tiny BB-check-saw-turn slice -> exact replay
                                        }
                                    } else {
                                        (false, false)
                                    };
                                let decs = sc.decs_hot();
                                let d_start = (seat.dec_start as usize).min(decs.len());
                                let d_end =
                                    d_start.saturating_add(seat.dec_count as usize).min(decs.len());
                                let rep_dec = select_hot_hand_scope_decision(
                                    hrule,
                                    &decs[d_start..d_end],
                                );
                                if rep_dec.is_some_and(|d| d.facing_bet()) {
                                    state.skipped_facing_any = true;
                                }
                                let bb = hand.bb_units.max(1) as f64;
                                let net_bb = player.net_units as f64 / bb;
                                let ev_net_bb = player.ev_net_units as f64 / bb;
                                state.acc.opps += 1;
                                if player.hole_len == 2 {
                                    if let Some(cidx) = Card::matrix_169_index(
                                        Card(player.hole_cards[0]),
                                        Card(player.hole_cards[1]),
                                    ) {
                                        state.matrix.known_hands += 1;
                                        let cell = &mut state.matrix.cells[cidx as usize];
                                        cell.opps += 1;
                                        if let Some(d) = rep_dec {
                                            bump_action_counters(
                                                d.action(),
                                                (d.dec_tags(allin_mode) & DTAG_IS_MODE_ALLIN) != 0,
                                                &mut cell.fold,
                                                &mut cell.check,
                                                &mut cell.call,
                                                &mut cell.bet_raise,
                                                &mut cell.allin,
                                            );
                                        }
                                        cell.ev_bb_sum += ev_net_bb;
                                        cell.net_bb_sum += net_bb;
                                        if req.max_sample_hands == 0
                                            || cell.hand_uids.len() < req.max_sample_hands
                                        {
                                            cell.hand_uids.push(hand.hand_uid);
                                        }
                                    } else {
                                        state.matrix.unknown_hands += 1;
                                    }
                                } else {
                                    state.matrix.unknown_hands += 1;
                                }
                                let cat_opt = if exact_saw_river {
                                    resolve_postflop_category(hand, player, Street::River)
                                } else if exact_saw_turn {
                                    resolve_postflop_category(hand, player, Street::Turn)
                                } else if saw_flop {
                                    resolve_postflop_category(hand, player, Street::Flop)
                                } else {
                                    None
                                };
                                if let Some(cat) = cat_opt {
                                    state.categories.classified_count += 1;
                                    let cb = &mut state.categories.categories[cat as usize];
                                    cb.count += 1;
                                    if let Some(d) = rep_dec {
                                        bump_action_counters(
                                            d.action(),
                                            (d.dec_tags(allin_mode) & DTAG_IS_MODE_ALLIN) != 0,
                                            &mut cb.fold,
                                            &mut cb.check,
                                            &mut cb.call,
                                            &mut cb.bet_raise,
                                            &mut cb.allin,
                                        );
                                    }
                                    cb.ev_bb_sum += ev_net_bb;
                                    cb.net_bb_sum += net_bb;
                                    if req.max_sample_hands == 0
                                        || cb.sample_hand_uids.len() < req.max_sample_hands
                                    {
                                        cb.sample_hand_uids.push(hand.hand_uid);
                                    }
                                } else {
                                    state.categories.unclassified_count += 1;
                                }
                                return true;
                            }
                            return false; // Matched action -> full replay
                        }
                    }
                }
            }
        }
        // 2. Cold (no sidecar) zero-replay path for `VPIP` (`ActedPre` -> `Vpip`)
        if hrule.cold_vpip_exact {
            if let Some((acted_pre, vpip, _pfr, _sf)) =
                exact_preflop_flags_without_replay(hand, player, false, false)
            {
                if !acted_pre {
                    return true;
                }
                if !vpip
                    && hand.bb_units > 0
                    && hand.straddle_units == 0
                    && (player.preflop_flags
                        & (pf_flags::SAW_FLOP
                            | pf_flags::HAD_ALLIN
                            | pf_flags::POSTED_STRADDLE
                            | pf_flags::WON_ANY_POT))
                        == 0
                    && player.net_units <= 0
                    && player.starting_stack
                        > hand
                            .bb_units
                            .saturating_mul(3)
                            .saturating_add(hand.ante_units.saturating_mul(2))
                    && (canonical_hero_position(hand, player) != Position::Bb as u8
                        || (player.preflop_flags
                            & (pf_flags::THREE_BET_OPP
                                | pf_flags::FOUR_BET_OPP
                                | pf_flags::FOLD_TO_3BET_OPP))
                            != 0)
                {
                    state.skipped_facing_any = true;
                    let bb = hand.bb_units.max(1) as f64;
                    let net_bb = player.net_units as f64 / bb;
                    let ev_net_bb = player.ev_net_units as f64 / bb;
                    state.acc.opps += 1;
                    if player.hole_len == 2 {
                        if let Some(cidx) = Card::matrix_169_index(
                            Card(player.hole_cards[0]),
                            Card(player.hole_cards[1]),
                        ) {
                            state.matrix.known_hands += 1;
                            let cell = &mut state.matrix.cells[cidx as usize];
                            cell.opps += 1;
                            cell.fold += 1;
                            cell.ev_bb_sum += ev_net_bb;
                            cell.net_bb_sum += net_bb;
                            if req.max_sample_hands == 0
                                || cell.hand_uids.len() < req.max_sample_hands
                            {
                                cell.hand_uids.push(hand.hand_uid);
                            }
                        } else {
                            state.matrix.unknown_hands += 1;
                        }
                    } else {
                        state.matrix.unknown_hands += 1;
                    }
                    state.categories.unclassified_count += 1;
                    return true;
                }
            }
        }
        return false;
    }

    // 3. Decision-scope Lean/Full `decisions_hot.bin` + `decisions_ev.bin` pre-filter & miss fast-path!
    if let (Some(ref drule), Some(sc)) = (fast.dec_rule, sidecar) {
        let h_idx = player.hand_local_idx as usize;
        let offsets = sc.hand_seat_offsets();
        if h_idx + 1 >= offsets.len() {
            return false;
        }
        let s_start = offsets[h_idx] as usize;
        let s_end = offsets[h_idx + 1] as usize;
        let seats = sc.seats_hot();
        if s_end > seats.len() {
            return false;
        }
        let Some((rel, seat)) = seats[s_start..s_end]
            .iter()
            .enumerate()
            .find(|(_, s)| s.seat_idx == player.seat_idx)
        else {
            return false;
        };
        let si = s_start + rel;
        if (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) != 0 {
            return false;
        }
        let decs = sc.decs_hot();
        let d_start = (seat.dec_start as usize).min(decs.len());
        let d_end = d_start.saturating_add(seat.dec_count as usize).min(decs.len());
        let mut chosen: Option<(usize, bool)> = None;
        for di in d_start..d_end {
            let (opp_ok, act_ok) = drule.eval_hot_dec(&decs[di], allin_mode);
            if !opp_ok {
                continue;
            }
            if chosen.is_none() {
                chosen = Some((di, act_ok));
            }
            if act_ok {
                chosen = Some((di, true));
                break;
            }
        }
        let Some((di, matched)) = chosen else {
            return true; // Zero opportunities for this seat -> skip Zstd & replay completely!
        };
        if matched {
            // Wave 4 zero-`events.zst` matched-seat path via `decisions_lines.bin` v2 + `decisions_ev.bin` v2
            // (and full 5-`SizingBasis` + `facing_hists` when `decisions_num.bin` v2 is present)!
            if !fast.dec_matched_need_lines {
                return false;
            }
            let (Some(hands_meta), Some(decs_lines), Some(line_tokens)) = (
                sc.hands_line_meta(),
                sc.decs_lines(),
                sc.line_tokens(),
            ) else {
                return false;
            };
            let Some(meta) = hands_meta.get(h_idx) else {
                return false;
            };
            let Some(dl) = decs_lines.get(di) else {
                return false;
            };
            let dn_opt = sc.decs_num().and_then(|s| s.get(di));
            let dh = &decs[di];
            let act = dh.action();
            let st_u8 = dh.street_u8();
            if st_u8 >= 4 {
                return false;
            }
            let st_enum = Street::from_u8(st_u8);
            let facing_bet = dh.facing_bet();
            let dd_wants_seat = inline_dd.is_some_and(|dd_spec| {
                matches!(dd_spec.set, HandSet::Action | HandSet::Opportunity)
                    && (!dd_spec.only_with_hole_cards || player.hole_len > 0)
            });
            let dd_needs_entry = dd_wants_seat
                && !state.can_skip_dd_entry(hand.timestamp_utc, hand.hand_uid);
            let hero_aggr = matches!(act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn);

            // Validate sizing availability BEFORE mutating `state`:
            // - With `decisions_num.bin` (`dn_opt.is_some()`): ALL 5 `SizingBasis` + `facing_hists` + `inline_dd` exact!
            // - With Lean `decisions_lines.bin` only (`dn_opt.is_none()`): exact for `!track_facing`, no `InBB`,
            //   no facing-bet `dd_needs_entry`, and postflop non-facing (`st_u8 >= 1 && !facing_bet && dl.n_bets == 0`)
            //   for `AmountToInitialPot`/`AmountToPrevAction`/`PlPotPct` (or `AmountToPot`-only on any street).
            let lean_own_bp: Option<i64> = if dn_opt.is_some() {
                None
            } else {
                if state.track_facing
                    || (facing_bet && dd_needs_entry)
                    || req.histograms.iter().any(|h| h.basis == SizingBasis::InBB)
                    || inline_dd.is_some_and(|d| {
                        d.sizing_basis == SizingBasis::InBB || d.is_facing_bet == Some(true)
                    })
                {
                    return false;
                }
                let needs_non_pot_basis = req
                    .histograms
                    .iter()
                    .any(|h| h.basis != SizingBasis::AmountToPot)
                    || (dd_needs_entry
                        && inline_dd
                            .is_some_and(|d| d.sizing_basis != SizingBasis::AmountToPot));
                if hero_aggr && needs_non_pot_basis && (st_u8 == 0 || facing_bet || dl.n_bets != 0)
                {
                    return false;
                }
                if hero_aggr {
                    if dl.bet_size_off == 0xFF {
                        None
                    } else {
                        let Some(bet_sizes) = sc.bet_sizes() else {
                            return false;
                        };
                        let Some(sz_idx) =
                            (meta.bet_size_start as usize).checked_add(dl.bet_size_off as usize)
                        else {
                            return false;
                        };
                        let Some(&sz) = bet_sizes.get(sz_idx) else {
                            return false;
                        };
                        // Guard against extreme-pot f64 truncation boundary so `sz as i64 == ratio_bp(...)` 100%.
                        if !sz.is_finite()
                            || sz < 0.0
                            || sz > 1e9
                            || hand.bb_units > 1_000_000_000
                            || sz.fract() > 0.999_999_999
                        {
                            return false;
                        }
                        Some(sz as i64)
                    }
                } else {
                    None
                }
            };

            let (ev_node_units, net_node_units) = if let Some(dn) = dn_opt {
                (dn.ev_from_node_units, dn.net_from_node_units)
            } else if let Some(de) = sc.decs_ev().and_then(|s| s.get(di)) {
                (de.ev_from_node_units, de.net_from_node_units)
            } else {
                return false;
            };
            let seat_ev_inv = if let Some(se) = sc.seats_ev().and_then(|s| s.get(si)) {
                se.hero_net_invested_at_street()
            } else if let Some(sn) = sc.seats_num().and_then(|s| s.get(si)) {
                sn.hero_net_invested_at_street
            } else {
                return false;
            };
            let Some((next_v, next_hf, next_hb)) = scan_next_actions_from_lines(
                meta,
                line_tokens,
                st_u8 as usize,
                dl.street_tok_end as usize,
                player.seat_idx,
                act,
            ) else {
                return false;
            };

            // All checks passed without mutating `state` — now accumulate 100% bit-exactly!
            let has_facing = if let Some(dn) = dn_opt {
                dn.to_call > 0 && dn.facing_aggr_bet_eff > 0
            } else {
                facing_bet
            };
            let track_facing_now = has_facing && state.track_facing;
            if has_facing && !state.track_facing {
                state.skipped_facing_any = true;
            }
            let bb = hand.bb_units.max(1) as f64;
            let net_bb = player.net_units as f64 / bb;
            let ev_net_bb = player.ev_net_units as f64 / bb;
            let ev_node_bb = ev_node_units as f64 / bb;
            let net_node_bb = net_node_units as f64 / bb;
            let net_cur = player.net_units as f64 / UNIT_SCALE as f64;
            let ev_cur = player.ev_net_units as f64 / UNIT_SCALE as f64;
            let is_ai = (dh.dec_tags(allin_mode) & DTAG_IS_MODE_ALLIN) != 0;

            let mut h_inv = seat_ev_inv;
            let max_ev_st = (seat.sidecar_flags >> 2) & 0x03;
            let folded_st = (seat.sidecar_flags >> 4) & 0x07;
            let mut stop_st = replay_opts.max_street;
            let mut early_stopped = max_ev_st > replay_opts.max_street;
            if !replay_opts.need_after_hero_fold && folded_st < 4 {
                stop_st = stop_st.min(folded_st);
                early_stopped = true;
            }
            if early_stopped {
                for slot in &mut h_inv[(stop_st as usize + 1)..4] {
                    *slot = 0;
                }
            }

            state.acc.opps += 1;
            state.acc.actions += 1;
            state.acc.net_bb_total += net_bb;
            state.acc.ev_net_bb_total += ev_net_bb;
            state.acc.ev_from_node_bb_total += ev_node_bb;
            state.acc.net_from_node_bb_total += net_node_bb;
            for k in 0..4 {
                state.acc.ev_from_street_bb_total[k] +=
                    (player.ev_net_units + h_inv[k]) as f64 / bb;
            }
            state.acc.net_currency_total += net_cur;
            state.acc.ev_currency_total += ev_cur;
            let flags = player.preflop_flags;
            state.extended.won_hand_cases += u64::from(flags & pf_flags::WON_ANY_POT != 0);
            state.extended.went_to_sd_cases += u64::from(flags & pf_flags::WENT_TO_SD != 0);
            state.extended.won_at_sd_cases += u64::from(flags & pf_flags::WON_AT_SD != 0);
            state.acc.lost_at_sd_cases += u64::from(flags & pf_flags::LOST_AT_SD != 0);
            if let Some(v) = next_v {
                state.extended.next_villain_fcr.record(v);
            }
            if let Some(hf) = next_hf {
                state.extended.next_hero_fcr.record(hf);
            }
            if let Some(hb) = next_hb {
                state.extended.next_hero_bx.record(hb);
            }

            let strength_slot = if st_enum != Street::Preflop {
                resolve_postflop_strength_slot(hand, player, st_enum)
            } else {
                None
            };
            if let Some(slot) = strength_slot {
                let s = (slot as usize).min(H2N_STRENGTH_SLOTS - 1);
                state.extended.known_strength_count += 1;
                if is_weak_strength_slot(slot) {
                    state.extended.weak_count += 1;
                    state.extended.weak_ev_bb_sum += ev_node_bb;
                }
                state.extended.strength_counts[s] += 1;
                state.postflop_diagram.classified_count += 1;
                let cls_b = &mut state.postflop_diagram.classes[s];
                cls_b.count += 1;
                cls_b.ev_from_node_bb_sum += ev_node_bb;
                cls_b.net_bb_sum += net_bb;
                if req.max_sample_hands == 0 || cls_b.sample_hand_uids.len() < req.max_sample_hands {
                    cls_b.sample_hand_uids.push(hand.hand_uid);
                }
            } else {
                state.postflop_diagram.unclassified_count += 1;
            }

            if hero_aggr {
                for h in &mut state.hists {
                    let bp_opt = if let Some(dn) = dn_opt {
                        measure_bp_from_dec_num(h.basis, dn, st_enum, act, hand.bb_units)
                    } else {
                        match h.basis {
                            SizingBasis::AmountToPot
                            | SizingBasis::AmountToInitialPot
                            | SizingBasis::PlPotPct => lean_own_bp,
                            SizingBasis::AmountToPrevAction => None,
                            SizingBasis::InBB => unreachable!(),
                        }
                    };
                    if let Some(bp) = bp_opt {
                        h.record(
                            bp,
                            is_ai,
                            ev_node_bb,
                            net_bb,
                            strength_slot,
                            next_v,
                            next_hf,
                            next_hb,
                            hand.hand_uid,
                            req.max_sample_hands,
                        );
                    }
                }
            }
            if track_facing_now {
                let dn = dn_opt.unwrap();
                let facing_allin = (dl.bool_flags & DIST_DBOOL_FACING_ALLIN) != 0;
                let facing_aggr_is_raise = (dl.bool_flags & DIST_DBOOL_FACING_AGGR_IS_RAISE) != 0;
                for fh in &mut state.facing_hists {
                    if let Some(bp) = measure_facing_bp_from_dec_num(
                        fh.basis,
                        dn,
                        facing_aggr_is_raise,
                        st_enum,
                        hand.bb_units,
                    ) {
                        fh.record_facing(
                            bp,
                            facing_allin,
                            true,
                            act,
                            ev_node_bb,
                            net_bb,
                            strength_slot,
                            hand.hand_uid,
                            req.max_sample_hands,
                        );
                    }
                }
            }

            let combo_opt = if player.hole_len == 2 {
                Card::matrix_169_index(Card(player.hole_cards[0]), Card(player.hole_cards[1]))
            } else {
                None
            };
            if let Some(cidx) = combo_opt {
                state.matrix.known_hands += 1;
                let cell = &mut state.matrix.cells[cidx as usize];
                cell.opps += 1;
                cell.actions += 1;
                bump_action_counters(
                    act,
                    is_ai,
                    &mut cell.fold,
                    &mut cell.check,
                    &mut cell.call,
                    &mut cell.bet_raise,
                    &mut cell.allin,
                );
                cell.ev_bb_sum += ev_node_bb;
                cell.net_bb_sum += net_bb;
                cell.action_ev_bb_sum += ev_node_bb;
                cell.action_net_bb_sum += net_bb;
                if req.max_sample_hands == 0 || cell.hand_uids.len() < req.max_sample_hands {
                    cell.hand_uids.push(hand.hand_uid);
                }
            } else {
                state.matrix.unknown_hands += 1;
            }

            let dec_cat = if st_enum == Street::Preflop {
                None
            } else {
                resolve_postflop_category(hand, player, st_enum)
            };
            if let Some(cat) = dec_cat {
                state.categories.classified_count += 1;
                let cb = &mut state.categories.categories[cat as usize];
                cb.count += 1;
                cb.actions += 1;
                bump_action_counters(
                    act,
                    is_ai,
                    &mut cb.fold,
                    &mut cb.check,
                    &mut cb.call,
                    &mut cb.bet_raise,
                    &mut cb.allin,
                );
                cb.ev_bb_sum += ev_node_bb;
                cb.net_bb_sum += net_bb;
                cb.action_ev_bb_sum += ev_node_bb;
                cb.action_net_bb_sum += net_bb;
                if req.max_sample_hands == 0 || cb.sample_hand_uids.len() < req.max_sample_hands {
                    cb.sample_hand_uids.push(hand.hand_uid);
                }
            } else {
                state.categories.unclassified_count += 1;
            }

            if dd_wants_seat {
                if !dd_needs_entry {
                    state.dd_matched_total += 1;
                } else {
                    let dd_spec = inline_dd.unwrap();
                    let dd_own_bp = if hero_aggr {
                        if let Some(dn) = dn_opt {
                            measure_bp_from_dec_num(
                                dd_spec.sizing_basis,
                                dn,
                                st_enum,
                                act,
                                hand.bb_units,
                            )
                        } else {
                            match dd_spec.sizing_basis {
                                SizingBasis::AmountToPot
                                | SizingBasis::AmountToInitialPot
                                | SizingBasis::PlPotPct => lean_own_bp,
                                SizingBasis::AmountToPrevAction => None,
                                SizingBasis::InBB => unreachable!(),
                            }
                        }
                    } else {
                        None
                    };
                    let dd_facing_bp = if has_facing {
                        dn_opt.and_then(|dn| {
                            let facing_aggr_is_raise =
                                (dl.bool_flags & DIST_DBOOL_FACING_AGGR_IS_RAISE) != 0;
                            measure_facing_bp_from_dec_num(
                                dd_spec.sizing_basis,
                                dn,
                                facing_aggr_is_raise,
                                st_enum,
                                hand.bb_units,
                            )
                        })
                    } else {
                        None
                    };
                    state.push_dd_candidate(
                        DrilldownEntry {
                            hand_uid: hand.hand_uid,
                            player_id: player.player_id,
                            segment_id: seg_id,
                            hand_local_idx: player.hand_local_idx,
                            seat_idx: player.seat_idx,
                            timestamp_utc: hand.timestamp_utc,
                            room: Room::from_u8(hand.room_id),
                            position: Position::from_u8(canonical_table_position(hand, player)),
                            hole_cards: player.hole_cards,
                            hole_len: player.hole_len,
                            combo_169: combo_opt,
                            postflop_category: dec_cat,
                            street: Some(st_enum),
                            action: Some(act),
                            sizing_bp: None,
                            net_bb,
                            ev_net_bb,
                            ev_from_node_bb: ev_node_bb,
                            is_action: true,
                            matched_stat_id: def.id.clone(),
                        },
                        dd_own_bp,
                        dd_facing_bp,
                    );
                }
            }
            return true;
        }
        // Opportunity matched, action MISSED (e.g. checked flop on `CBET_FLOP`, or called/raised on `FOLD_TO_CBET`):
        let dh = &decs[di];
        let act = dh.action();
        let st_u8 = dh.street_u8();
        if st_u8 >= 4 {
            return false;
        }
        let st_enum = Street::from_u8(st_u8);
        let dn_opt = sc.decs_num().and_then(|s| s.get(di));
        let dl_opt = sc.decs_lines().and_then(|s| s.get(di));
        let has_num_and_lines = dn_opt.is_some() && dl_opt.is_some();
        let should_size = !req.histogram_actions_only
            && matches!(act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn);
        if should_size && dn_opt.is_none() {
            return false;
        }
        let facing_bet = dh.facing_bet();
        let has_facing = if let Some(dn) = dn_opt {
            dn.to_call > 0 && dn.facing_aggr_bet_eff > 0
        } else {
            facing_bet
        };
        let track_facing_now = has_facing && state.track_facing;
        if track_facing_now && !has_num_and_lines {
            return false;
        }
        let dd_wants_seat = inline_dd.is_some_and(|dd_spec| {
            matches!(dd_spec.set, HandSet::Miss | HandSet::Opportunity)
                && (!dd_spec.only_with_hole_cards || player.hole_len > 0)
        });
        let dd_needs_entry = dd_wants_seat
            && !state.can_skip_dd_entry(hand.timestamp_utc, hand.hand_uid);
        if dd_needs_entry && !has_num_and_lines {
            return false;
        }
        let ev_node_units = if let Some(dn) = dn_opt {
            dn.ev_from_node_units
        } else if let Some(de) = sc.decs_ev().and_then(|s| s.get(di)) {
            de.ev_from_node_units
        } else {
            return false;
        };
        if has_facing && !state.track_facing {
            state.skipped_facing_any = true;
        }
        let bb = hand.bb_units.max(1) as f64;
        let ev_node_bb = ev_node_units as f64 / bb;
        let net_bb = player.net_units as f64 / bb;
        let ev_net_bb = player.ev_net_units as f64 / bb;
        let is_ai = (dh.dec_tags(allin_mode) & DTAG_IS_MODE_ALLIN) != 0;
        let strength_slot = if (should_size || track_facing_now) && st_enum != Street::Preflop {
            resolve_postflop_strength_slot(hand, player, st_enum)
        } else {
            None
        };
        state.acc.opps += 1;
        if should_size {
            let dn = dn_opt.unwrap();
            for h in &mut state.hists {
                if let Some(bp) = measure_bp_from_dec_num(h.basis, dn, st_enum, act, hand.bb_units)
                {
                    h.record(
                        bp,
                        is_ai,
                        ev_node_bb,
                        net_bb,
                        strength_slot,
                        None,
                        None,
                        None,
                        hand.hand_uid,
                        req.max_sample_hands,
                    );
                }
            }
        }
        if track_facing_now {
            let dn = dn_opt.unwrap();
            let dl = dl_opt.unwrap();
            let facing_allin = (dl.bool_flags & DIST_DBOOL_FACING_ALLIN) != 0;
            let facing_aggr_is_raise = (dl.bool_flags & DIST_DBOOL_FACING_AGGR_IS_RAISE) != 0;
            for fh in &mut state.facing_hists {
                if let Some(bp) = measure_facing_bp_from_dec_num(
                    fh.basis,
                    dn,
                    facing_aggr_is_raise,
                    st_enum,
                    hand.bb_units,
                ) {
                    fh.record_facing(
                        bp,
                        facing_allin,
                        false,
                        act,
                        ev_node_bb,
                        net_bb,
                        strength_slot,
                        hand.hand_uid,
                        req.max_sample_hands,
                    );
                }
            }
        }
        let combo_opt = if player.hole_len == 2 {
            Card::matrix_169_index(Card(player.hole_cards[0]), Card(player.hole_cards[1]))
        } else {
            None
        };
        if let Some(cidx) = combo_opt {
            state.matrix.known_hands += 1;
            let cell = &mut state.matrix.cells[cidx as usize];
            cell.opps += 1;
            bump_action_counters(
                act,
                is_ai,
                &mut cell.fold,
                &mut cell.check,
                &mut cell.call,
                &mut cell.bet_raise,
                &mut cell.allin,
            );
            cell.ev_bb_sum += ev_node_bb;
            cell.net_bb_sum += net_bb;
            if req.max_sample_hands == 0 || cell.hand_uids.len() < req.max_sample_hands {
                cell.hand_uids.push(hand.hand_uid);
            }
        } else {
            state.matrix.unknown_hands += 1;
        }
        let dec_cat = if st_enum == Street::Preflop {
            None
        } else {
            resolve_postflop_category(hand, player, st_enum)
        };
        if let Some(cat) = dec_cat {
            state.categories.classified_count += 1;
            let cb = &mut state.categories.categories[cat as usize];
            cb.count += 1;
            bump_action_counters(
                act,
                is_ai,
                &mut cb.fold,
                &mut cb.check,
                &mut cb.call,
                &mut cb.bet_raise,
                &mut cb.allin,
            );
            cb.ev_bb_sum += ev_node_bb;
            cb.net_bb_sum += net_bb;
            if req.max_sample_hands == 0 || cb.sample_hand_uids.len() < req.max_sample_hands {
                cb.sample_hand_uids.push(hand.hand_uid);
            }
        } else {
            state.categories.unclassified_count += 1;
        }
        if dd_wants_seat {
            if !dd_needs_entry {
                state.dd_matched_total += 1;
            } else {
                let dd_spec = inline_dd.unwrap();
                let dn = dn_opt.unwrap();
                let dl = dl_opt.unwrap();
                let dd_own_bp = if matches!(act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn) {
                    measure_bp_from_dec_num(dd_spec.sizing_basis, dn, st_enum, act, hand.bb_units)
                } else {
                    None
                };
                let dd_facing_bp = if has_facing {
                    let facing_aggr_is_raise =
                        (dl.bool_flags & DIST_DBOOL_FACING_AGGR_IS_RAISE) != 0;
                    measure_facing_bp_from_dec_num(
                        dd_spec.sizing_basis,
                        dn,
                        facing_aggr_is_raise,
                        st_enum,
                        hand.bb_units,
                    )
                } else {
                    None
                };
                state.push_dd_candidate(
                    DrilldownEntry {
                        hand_uid: hand.hand_uid,
                        player_id: player.player_id,
                        segment_id: seg_id,
                        hand_local_idx: player.hand_local_idx,
                        seat_idx: player.seat_idx,
                        timestamp_utc: hand.timestamp_utc,
                        room: Room::from_u8(hand.room_id),
                        position: Position::from_u8(canonical_table_position(hand, player)),
                        hole_cards: player.hole_cards,
                        hole_len: player.hole_len,
                        combo_169: combo_opt,
                        postflop_category: dec_cat,
                        street: Some(st_enum),
                        action: Some(act),
                        sizing_bp: None,
                        net_bb,
                        ev_net_bb,
                        ev_from_node_bb: ev_node_bb,
                        is_action: false,
                        matched_stat_id: def.id.clone(),
                    },
                    dd_own_bp,
                    dd_facing_bp,
                );
            }
        }
        return true;
    }

    false
}

struct DistState {
    acc: StatAccumulator,
    extended: ExtendedStatSummary,
    hists: Vec<HistAcc>,
    facing_hists: Vec<HistAcc>,
    track_facing: bool,
    skipped_facing_any: bool,
    matrix: Matrix13x13,
    categories: PostflopCategoryBreakdown,
    postflop_diagram: PostflopDiagram19,
    dd_matched_total: u64,
    dd_top: Vec<(DrilldownEntry, Option<i64>, Option<i64>)>,
    dd_cap: usize,
    dd_worst_ts_uid: Option<(i64, u64)>,
}

impl DistState {
    fn new(req: &CellDistributionRequest, dd_cap: usize, track_facing: bool) -> Self {
        Self {
            acc: StatAccumulator::default(),
            extended: ExtendedStatSummary::default(),
            hists: req.histograms.iter().map(HistAcc::new).collect(),
            facing_hists: if track_facing {
                req.histograms.iter().map(HistAcc::new).collect()
            } else {
                Vec::new()
            },
            track_facing,
            skipped_facing_any: false,
            matrix: Matrix13x13::empty(),
            categories: PostflopCategoryBreakdown::empty(),
            postflop_diagram: PostflopDiagram19::empty(),
            dd_matched_total: 0,
            dd_top: Vec::new(),
            dd_cap,
            dd_worst_ts_uid: None,
        }
    }

    fn compact_dd_top(&mut self) {
        if self.dd_top.len() > 1 {
            self.dd_top.sort_unstable_by_key(|(e, _, _)| dd_sort_key(e));
            self.dd_top
                .dedup_by_key(|(e, _, _)| (e.hand_uid, e.player_id, e.seat_idx));
            if self.dd_cap > 0 && self.dd_top.len() > self.dd_cap {
                self.dd_top.truncate(self.dd_cap);
            }
        }
        self.dd_worst_ts_uid = if self.dd_cap > 0 && self.dd_top.len() >= self.dd_cap {
            self.dd_top
                .last()
                .map(|(e, _, _)| (e.timestamp_utc, e.hand_uid))
        } else {
            None
        };
    }

    /// Soundly skips allocating a `DrilldownEntry` when `dd_top` is full and `(ts, hand_uid)`
    /// is strictly older than the worst retained entry (strict `<` preserves same-hand seat ties).
    #[inline]
    fn can_skip_dd_entry(&self, ts: i64, hand_uid: u64) -> bool {
        self.dd_worst_ts_uid
            .is_some_and(|(w_ts, w_uid)| (ts, hand_uid) < (w_ts, w_uid))
    }

    #[inline]
    fn push_dd_candidate(
        &mut self,
        entry: DrilldownEntry,
        own_sizing_bp: Option<i64>,
        facing_sizing_bp: Option<i64>,
    ) {
        self.dd_matched_total += 1;
        self.dd_top.push((entry, own_sizing_bp, facing_sizing_bp));
        if self.dd_cap > 0
            && (self.dd_top.len() >= self.dd_cap.saturating_mul(2).max(64)
                || (self.dd_cap == 1 && self.dd_worst_ts_uid.is_none()))
        {
            self.compact_dd_top();
        }
    }

    fn merge(&mut self, other: &Self, max_samples: usize) {
        self.acc.merge(&other.acc);
        self.extended.merge(&other.extended);
        for (dst, src) in self.hists.iter_mut().zip(other.hists.iter()) {
            dst.merge(src, max_samples);
        }
        for (dst, src) in self.facing_hists.iter_mut().zip(other.facing_hists.iter()) {
            dst.merge(src, max_samples);
        }
        self.skipped_facing_any |= other.skipped_facing_any;
        self.matrix.known_hands += other.matrix.known_hands;
        self.matrix.unknown_hands += other.matrix.unknown_hands;
        for i in 0..169 {
            let d = &mut self.matrix.cells[i];
            let s = &other.matrix.cells[i];
            d.opps += s.opps;
            d.actions += s.actions;
            d.fold += s.fold;
            d.check += s.check;
            d.call += s.call;
            d.bet_raise += s.bet_raise;
            d.allin += s.allin;
            d.ev_bb_sum += s.ev_bb_sum;
            d.action_ev_bb_sum += s.action_ev_bb_sum;
            d.net_bb_sum += s.net_bb_sum;
            d.action_net_bb_sum += s.action_net_bb_sum;
            if max_samples == 0 {
                d.hand_uids.extend_from_slice(&s.hand_uids);
            } else if d.hand_uids.len() < max_samples {
                let take = max_samples - d.hand_uids.len();
                d.hand_uids.extend(s.hand_uids.iter().copied().take(take));
            }
        }
        self.categories.classified_count += other.categories.classified_count;
        self.categories.unclassified_count += other.categories.unclassified_count;
        for i in 0..6 {
            let d = &mut self.categories.categories[i];
            let s = &other.categories.categories[i];
            d.count += s.count;
            d.actions += s.actions;
            d.fold += s.fold;
            d.check += s.check;
            d.call += s.call;
            d.bet_raise += s.bet_raise;
            d.allin += s.allin;
            d.ev_bb_sum += s.ev_bb_sum;
            d.action_ev_bb_sum += s.action_ev_bb_sum;
            d.net_bb_sum += s.net_bb_sum;
            d.action_net_bb_sum += s.action_net_bb_sum;
            if max_samples == 0 {
                d.sample_hand_uids.extend_from_slice(&s.sample_hand_uids);
            } else if d.sample_hand_uids.len() < max_samples {
                let take = max_samples - d.sample_hand_uids.len();
                d.sample_hand_uids
                    .extend(s.sample_hand_uids.iter().copied().take(take));
            }
        }
        self.postflop_diagram.classified_count += other.postflop_diagram.classified_count;
        self.postflop_diagram.unclassified_count += other.postflop_diagram.unclassified_count;
        for i in 0..H2N_STRENGTH_SLOTS {
            let d = &mut self.postflop_diagram.classes[i];
            let s = &other.postflop_diagram.classes[i];
            d.count += s.count;
            d.ev_from_node_bb_sum += s.ev_from_node_bb_sum;
            d.net_bb_sum += s.net_bb_sum;
            if max_samples == 0 {
                d.sample_hand_uids.extend_from_slice(&s.sample_hand_uids);
            } else if d.sample_hand_uids.len() < max_samples {
                let take = max_samples - d.sample_hand_uids.len();
                d.sample_hand_uids
                    .extend(s.sample_hand_uids.iter().copied().take(take));
            }
        }
        self.dd_matched_total += other.dd_matched_total;
        if !other.dd_top.is_empty() {
            self.dd_top.extend(other.dd_top.iter().cloned());
            self.compact_dd_top();
        }
    }
}

#[inline]
fn dist_hand_precheck(
    hand: &HandRec,
    player: &PlayerHandRec,
    def: &PlainStatDef,
    batch: &CompiledBatch,
    global_filter: &crate::query::CompiledFilter,
) -> bool {
    let compiled_stat = &batch.stats[0];
    if !global_filter.matches_hand(hand, player) {
        return false;
    }
    // O(1) sound pre-replay scope & flag guards (skips ~80-90% of irrelevant hands before event replay!)
    match def.scope {
        StatScope::Flop | StatScope::Postflop => {
            if hand.board_lens[0] < 3 || (player.preflop_flags & pf_flags::SAW_FLOP) == 0 {
                return false;
            }
        }
        StatScope::Turn => {
            if hand.board_lens[0] < 4 || (player.preflop_flags & pf_flags::SAW_TURN) == 0 {
                return false;
            }
        }
        StatScope::River => {
            if hand.board_lens[0] < 5 || (player.preflop_flags & pf_flags::SAW_RIVER) == 0 {
                return false;
            }
        }
        _ => {}
    }
    if (batch.first_req_dec_tags & (DTAG_IS_PFA | DTAG_HERO_PFR)) != 0
        && (player.preflop_flags & pf_flags::PFR) == 0
    {
        return false;
    }
    if (batch.first_req_dec_tags & DTAG_HERO_VPIP) != 0
        && (player.preflop_flags & pf_flags::VPIP) == 0
    {
        return false;
    }
    if batch.first_req_pos_mask != 0
        && (batch.first_req_pos_mask & (1u16 << (canonical_hero_position(hand, player) & 15))) == 0
    {
        return false;
    }
    if let Some(pf) = &compiled_stat.per_stat_filter {
        if !pf.matches_hand(hand, player) {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn eval_dist_hand(
    seg_id: u32,
    hand: &HandRec,
    player: &PlayerHandRec,
    events: &[EventV2Rec],
    def: &PlainStatDef,
    batch: &CompiledBatch,
    global_filter: &crate::query::CompiledFilter,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    scratch: &mut HandScratch,
    state: &mut DistState,
) {
    if !dist_hand_precheck(hand, player, def, batch, global_filter) {
        return;
    }
    let replay_opts = batch.replay_opts_for_filter(global_filter);
    scratch.replay_with_opts(hand, player, events, replay_opts);
    eval_dist_replayed_hand(
        seg_id,
        hand,
        player,
        events,
        def,
        batch,
        global_filter,
        replay_opts,
        req,
        inline_dd,
        scratch,
        state,
    );
}

#[allow(clippy::too_many_arguments)]
fn eval_dist_prechecked_seats_multi_or_single(
    seg_id: u32,
    hand: &HandRec,
    targets: &[PlayerHandRec],
    events: &[EventV2Rec],
    def: &PlainStatDef,
    batch: &CompiledBatch,
    global_filter: &crate::query::CompiledFilter,
    replay_opts: ReplayOpts,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    multi: &mut MultiSeatScratch,
    state: &mut DistState,
) {
    if targets.is_empty() {
        return;
    }
    if targets.len() >= 2 && multi.replay_hand_multi_seat(hand, targets, events, replay_opts) {
        for p in targets {
            multi.with_seat_scratch(p.seat_idx, replay_opts.need_after_hero_fold, |scratch| {
                eval_dist_replayed_hand(
                    seg_id,
                    hand,
                    p,
                    events,
                    def,
                    batch,
                    global_filter,
                    replay_opts,
                    req,
                    inline_dd,
                    scratch,
                    state,
                );
            });
        }
    } else {
        for p in targets {
            multi.scratch.replay_with_opts(hand, p, events, replay_opts);
            eval_dist_replayed_hand(
                seg_id,
                hand,
                p,
                events,
                def,
                batch,
                global_filter,
                replay_opts,
                req,
                inline_dd,
                &multi.scratch,
                state,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_dist_seats_multi_or_single(
    seg_id: u32,
    hand: &HandRec,
    targets: &[PlayerHandRec],
    events: &[EventV2Rec],
    def: &PlainStatDef,
    batch: &CompiledBatch,
    global_filter: &crate::query::CompiledFilter,
    replay_opts: ReplayOpts,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    multi: &mut MultiSeatScratch,
    state: &mut DistState,
    eligible_buf: &mut Vec<PlayerHandRec>,
) {
    eligible_buf.clear();
    for &p in targets {
        if dist_hand_precheck(hand, &p, def, batch, global_filter) {
            eligible_buf.push(p);
        }
    }
    eval_dist_prechecked_seats_multi_or_single(
        seg_id,
        hand,
        eligible_buf,
        events,
        def,
        batch,
        global_filter,
        replay_opts,
        req,
        inline_dd,
        multi,
        state,
    );
}

#[allow(clippy::too_many_arguments)]
fn eval_dist_replayed_hand(
    seg_id: u32,
    hand: &HandRec,
    player: &PlayerHandRec,
    events: &[EventV2Rec],
    def: &PlainStatDef,
    batch: &CompiledBatch,
    global_filter: &crate::query::CompiledFilter,
    replay_opts: ReplayOpts,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    scratch: &HandScratch,
    state: &mut DistState,
) {
    let compiled_stat = &batch.stats[0];
    let bb = hand.bb_units.max(1) as f64;
    let net_bb = player.net_units as f64 / bb;
    let ev_net_bb = player.ev_net_units as f64 / bb;
    let net_cur = player.net_units as f64 / UNIT_SCALE as f64;
    let ev_cur = player.ev_net_units as f64 / UNIT_SCALE as f64;
    let record_match = |state: &mut DistState, ev_node_bb: f64, net_node_bb: f64| {
        state.acc.actions += 1;
        state.acc.net_bb_total += net_bb;
        state.acc.ev_net_bb_total += ev_net_bb;
        state.acc.ev_from_node_bb_total += ev_node_bb;
        state.acc.net_from_node_bb_total += net_node_bb;
        for k in 0..4 {
            state.acc.ev_from_street_bb_total[k] +=
                (player.ev_net_units + scratch.hero_net_invested_at_street[k]) as f64 / bb;
        }
        state.acc.net_currency_total += net_cur;
        state.acc.ev_currency_total += ev_cur;
        let flags = player.preflop_flags;
        state.extended.won_hand_cases += u64::from(flags & pf_flags::WON_ANY_POT != 0);
        state.extended.went_to_sd_cases += u64::from(flags & pf_flags::WENT_TO_SD != 0);
        state.extended.won_at_sd_cases += u64::from(flags & pf_flags::WON_AT_SD != 0);
        state.acc.lost_at_sd_cases += u64::from(flags & pf_flags::LOST_AT_SD != 0);
    };
    let combo_opt = if player.hole_len == 2 {
        Card::matrix_169_index(Card(player.hole_cards[0]), Card(player.hole_cards[1]))
    } else {
        None
    };

    if def.scope == StatScope::Hand {
        let stack_ok = !global_filter.has_any_stack_filter
            || global_filter.matches_hand_level_stacks(
                scratch.first_dec_own_stack as f64 / bb,
                scratch.first_dec_eff_stack as f64 / bb,
                scratch.first_dec_eff_vpip as f64 / bb,
                scratch.first_dec_pairwise as f64 / bb,
                player.starting_stack as f64 / bb,
                scratch.starting_eff_stack as f64 / bb,
            );
        if !stack_ok {
            return;
        }
        if let Some(pf) = &compiled_stat.per_stat_filter {
            if pf.has_any_stack_filter
                && !pf.matches_hand_level_stacks(
                    scratch.first_dec_own_stack as f64 / bb,
                    scratch.first_dec_eff_stack as f64 / bb,
                    scratch.first_dec_eff_vpip as f64 / bb,
                    scratch.first_dec_pairwise as f64 / bb,
                    player.starting_stack as f64 / bb,
                    scratch.starting_eff_stack as f64 / bb,
                )
            {
                return;
            }
        }
        let view = EvalView {
            hand,
            player,
            scratch,
            dec: None,
            allin_mode: global_filter.allin_mode,
        };
        if !compiled_stat.opp.eval(&view) {
            return;
        }
        state.acc.opps += 1;
        let matched = match def.value_mode {
            StatValueMode::Frequency | StatValueMode::Count => compiled_stat.act.eval(&view),
            StatValueMode::Mean { field, .. } => {
                state.acc.value_sum += view.read_field(field);
                true
            }
        };
        if matched {
            record_match(state, ev_net_bb, net_bb);
        }

        let rep_dec = select_hand_scope_decision_idx(def, scratch)
            .and_then(|i| scratch.decisions.get(i));
        if let Some(d) = rep_dec {
            let ev_node_bb = d.ev_from_node_units as f64 / bb;
            let is_ai = d.is_mode_allin(global_filter.allin_mode);
            let should_size = if req.histogram_actions_only {
                matched && matches!(d.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
            } else {
                matches!(d.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
            };
            let has_facing = d.to_call > 0 && d.facing_aggr_bet_eff > 0;
            let track_facing_now = has_facing && state.track_facing;
            if has_facing && !state.track_facing {
                state.skipped_facing_any = true;
            }
            let strength_slot = if (should_size || track_facing_now) && d.street != Street::Preflop {
                resolve_postflop_strength_slot(hand, player, d.street)
            } else {
                None
            };
            let (next_v, next_hf, next_hb) = if matched {
                scan_next_actions(events, d, player.seat_idx)
            } else {
                (None, None, None)
            };
            if matched {
                if let Some(v) = next_v {
                    state.extended.next_villain_fcr.record(v);
                }
                if let Some(hf) = next_hf {
                    state.extended.next_hero_fcr.record(hf);
                }
                if let Some(hb) = next_hb {
                    state.extended.next_hero_bx.record(hb);
                }
            }
            if should_size {
                for h in &mut state.hists {
                    if let Some(bp) = h.basis.measure_bp(d, hand.bb_units) {
                        h.record(
                            bp,
                            is_ai,
                            ev_node_bb,
                            net_bb,
                            strength_slot,
                            next_v,
                            next_hf,
                            next_hb,
                            hand.hand_uid,
                            req.max_sample_hands,
                        );
                    }
                }
            }
            if track_facing_now {
                for fh in &mut state.facing_hists {
                    if let Some(bp) = fh.basis.measure_facing_bp(d, hand.bb_units) {
                        fh.record_facing(
                            bp,
                            d.facing_allin,
                            matched,
                            d.action,
                            ev_node_bb,
                            net_bb,
                            strength_slot,
                            hand.hand_uid,
                            req.max_sample_hands,
                        );
                    }
                }
            }
        }
        if let Some(cidx) = combo_opt {
            state.matrix.known_hands += 1;
            let cell = &mut state.matrix.cells[cidx as usize];
            cell.opps += 1;
            if matched {
                cell.actions += 1;
            }
            if let Some(d) = rep_dec {
                bump_action_counters(
                    d.action,
                    d.is_mode_allin(global_filter.allin_mode),
                    &mut cell.fold,
                    &mut cell.check,
                    &mut cell.call,
                    &mut cell.bet_raise,
                    &mut cell.allin,
                );
            }
            cell.ev_bb_sum += ev_net_bb;
            cell.net_bb_sum += net_bb;
            if matched {
                cell.action_ev_bb_sum += ev_net_bb;
                cell.action_net_bb_sum += net_bb;
            }
            if req.max_sample_hands == 0 || cell.hand_uids.len() < req.max_sample_hands {
                cell.hand_uids.push(hand.hand_uid);
            }
        } else {
            state.matrix.unknown_hands += 1;
        }

        let (exact_saw_turn, exact_saw_river) = if player.hole_len >= 2 && scratch.saw_flop {
            if replay_opts.max_street >= 2 || hand.board_lens[0] < 4 {
                (scratch.saw_turn, scratch.saw_river)
            } else if (player.preflop_flags & pf_flags::SAW_RIVER) != 0 && hand.board_lens[0] >= 5 {
                (true, true)
            } else if (player.preflop_flags & pf_flags::SAW_TURN) != 0 && hand.board_lens[0] < 5 {
                (true, false)
            } else {
                let mut fold_st = 0xFFu8;
                for ev in events {
                    if ev.street < 4
                        && ev.actor_seat == player.seat_idx
                        && ev.action == ActionKind::Fold as u8
                    {
                        fold_st = ev.street;
                        break;
                    }
                }
                (
                    hand.board_lens[0] >= 4 && fold_st > 1,
                    hand.board_lens[0] >= 5 && fold_st > 2,
                )
            }
        } else {
            (scratch.saw_turn, scratch.saw_river)
        };

        let cat_opt = if exact_saw_river {
            resolve_postflop_category(hand, player, Street::River)
        } else if exact_saw_turn {
            resolve_postflop_category(hand, player, Street::Turn)
        } else if scratch.saw_flop {
            resolve_postflop_category(hand, player, Street::Flop)
        } else {
            None
        };
        if let Some(cat) = cat_opt {
            state.categories.classified_count += 1;
            let cb = &mut state.categories.categories[cat as usize];
            cb.count += 1;
            if matched {
                cb.actions += 1;
            }
            if let Some(d) = rep_dec {
                bump_action_counters(
                    d.action,
                    d.is_mode_allin(global_filter.allin_mode),
                    &mut cb.fold,
                    &mut cb.check,
                    &mut cb.call,
                    &mut cb.bet_raise,
                    &mut cb.allin,
                );
            }
            cb.ev_bb_sum += ev_net_bb;
            cb.net_bb_sum += net_bb;
            if matched {
                cb.action_ev_bb_sum += ev_net_bb;
                cb.action_net_bb_sum += net_bb;
            }
            if req.max_sample_hands == 0 || cb.sample_hand_uids.len() < req.max_sample_hands {
                cb.sample_hand_uids.push(hand.hand_uid);
            }
        } else {
            state.categories.unclassified_count += 1;
        }
        if let Some(dd_spec) = inline_dd {
            let set_ok = match dd_spec.set {
                HandSet::Action => matched,
                HandSet::Miss => !matched,
                HandSet::Opportunity => true,
            };
            if set_ok && (!dd_spec.only_with_hole_cards || player.hole_len > 0) {
                if state.can_skip_dd_entry(hand.timestamp_utc, hand.hand_uid) {
                    state.dd_matched_total += 1;
                } else {
                    let (own_bp, facing_bp) = if let Some(d) = rep_dec {
                        let own = if matches!(d.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn) {
                            dd_spec.sizing_basis.measure_bp(d, hand.bb_units)
                        } else {
                            None
                        };
                        let facing = if d.to_call > 0 && d.facing_aggr_bet_eff > 0 {
                            dd_spec.sizing_basis.measure_facing_bp(d, hand.bb_units)
                        } else {
                            None
                        };
                        (own, facing)
                    } else {
                        (None, None)
                    };
                    let dd_cat = match rep_dec {
                        Some(d) => resolve_postflop_category(hand, player, d.street),
                        None => cat_opt,
                    };
                    let ev_from_node_bb = rep_dec.map_or(ev_net_bb, |d| d.ev_from_node_units as f64 / bb);
                    state.push_dd_candidate(
                        DrilldownEntry {
                            hand_uid: hand.hand_uid,
                            player_id: player.player_id,
                            segment_id: seg_id,
                            hand_local_idx: player.hand_local_idx,
                            seat_idx: player.seat_idx,
                            timestamp_utc: hand.timestamp_utc,
                            room: Room::from_u8(hand.room_id),
                            position: Position::from_u8(canonical_table_position(hand, player)),
                            hole_cards: player.hole_cards,
                            hole_len: player.hole_len,
                            combo_169: combo_opt,
                            postflop_category: dd_cat,
                            street: rep_dec.map(|d| d.street),
                            action: rep_dec.map(|d| d.action),
                            sizing_bp: None,
                            net_bb,
                            ev_net_bb,
                            ev_from_node_bb,
                            is_action: matched,
                            matched_stat_id: def.id.clone(),
                        },
                        own_bp,
                        facing_bp,
                    );
                }
            }
        }
        return;
    }

    let start_own_bb = player.starting_stack as f64 / bb;
    let start_eff_bb = scratch.starting_eff_stack as f64 / bb;
    // For once-per-hand stats (`!def.every_decision`), pick the first opp-matching decision that
    // also matches `act` if any exists, otherwise the first opp-matching decision — matching
    // `vm.rs` & `drilldown.rs` 100% without double-counting into histograms or matrices.
    let mut chosen_single: Option<(usize, bool)> = None;
    if !def.every_decision {
        for (d_idx, dec) in scratch.decisions.iter().enumerate() {
            if !def.scope.matches_street(dec.street) {
                continue;
            }
            if !global_filter.matches_decision_stacks(
                dec.own_stack_before as f64 / bb,
                dec.eff_stack_at_decision as f64 / bb,
                dec.eff_stack_vpiped as f64 / bb,
                dec.pairwise_eff_stack as f64 / bb,
                start_own_bb,
                start_eff_bb,
            ) {
                continue;
            }
            if let Some(pf) = &compiled_stat.per_stat_filter {
                if !pf.matches_decision_stacks(
                    dec.own_stack_before as f64 / bb,
                    dec.eff_stack_at_decision as f64 / bb,
                    dec.eff_stack_vpiped as f64 / bb,
                    dec.pairwise_eff_stack as f64 / bb,
                    start_own_bb,
                    start_eff_bb,
                ) {
                    continue;
                }
            }
            let view = EvalView {
                hand,
                player,
                scratch,
                dec: Some(dec),
                allin_mode: global_filter.allin_mode,
            };
            if !compiled_stat.opp.eval(&view) {
                continue;
            }
            let matched = match def.value_mode {
                StatValueMode::Frequency | StatValueMode::Count => compiled_stat.act.eval(&view),
                StatValueMode::Mean { .. } => true,
            };
            if chosen_single.is_none() {
                chosen_single = Some((d_idx, matched));
            }
            if matched {
                chosen_single = Some((d_idx, true));
                break;
            }
        }
        if chosen_single.is_none() {
            return;
        }
    }

    let mut dd_emitted_for_hand = false;
    let (dec_start, dec_end) = match chosen_single {
        Some((target_idx, _)) => (target_idx, target_idx + 1),
        None => (0, scratch.decisions.len()),
    };
    for d_idx in dec_start..dec_end {
        let dec = &scratch.decisions[d_idx];
        let matched = if let Some((_, target_matched)) = chosen_single {
            state.acc.opps += 1;
            if let StatValueMode::Mean { field, .. } = def.value_mode {
                let view = EvalView {
                    hand,
                    player,
                    scratch,
                    dec: Some(dec),
                    allin_mode: global_filter.allin_mode,
                };
                state.acc.value_sum += view.read_field(field);
            }
            target_matched
        } else {
            if !def.scope.matches_street(dec.street) {
                continue;
            }
            if !global_filter.matches_decision_stacks(
                dec.own_stack_before as f64 / bb,
                dec.eff_stack_at_decision as f64 / bb,
                dec.eff_stack_vpiped as f64 / bb,
                dec.pairwise_eff_stack as f64 / bb,
                start_own_bb,
                start_eff_bb,
            ) {
                continue;
            }
            if let Some(pf) = &compiled_stat.per_stat_filter {
                if !pf.matches_decision_stacks(
                    dec.own_stack_before as f64 / bb,
                    dec.eff_stack_at_decision as f64 / bb,
                    dec.eff_stack_vpiped as f64 / bb,
                    dec.pairwise_eff_stack as f64 / bb,
                    start_own_bb,
                    start_eff_bb,
                ) {
                    continue;
                }
            }
            let view = EvalView {
                hand,
                player,
                scratch,
                dec: Some(dec),
                allin_mode: global_filter.allin_mode,
            };
            if !compiled_stat.opp.eval(&view) {
                continue;
            }
            state.acc.opps += 1;
            match def.value_mode {
                StatValueMode::Frequency | StatValueMode::Count => compiled_stat.act.eval(&view),
                StatValueMode::Mean { field, .. } => {
                    state.acc.value_sum += view.read_field(field);
                    true
                }
            }
        };

        let ev_node_bb = dec.ev_from_node_units as f64 / bb;
        let net_node_bb = dec.net_from_node_units as f64 / bb;
        let is_ai = dec.is_mode_allin(global_filter.allin_mode);
        let should_size = if req.histogram_actions_only {
            matched && matches!(dec.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
        } else {
            matches!(dec.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
        };
        let has_facing = dec.to_call > 0 && dec.facing_aggr_bet_eff > 0;
        let track_facing_now = has_facing && state.track_facing;
        if has_facing && !state.track_facing {
            state.skipped_facing_any = true;
        }
        let strength_slot =
            if (matched || should_size || track_facing_now) && dec.street != Street::Preflop {
                resolve_postflop_strength_slot(hand, player, dec.street)
            } else {
                None
            };
        let (next_v, next_hf, next_hb) = if matched {
            scan_next_actions(events, dec, player.seat_idx)
        } else {
            (None, None, None)
        };

        if matched {
            record_match(state, ev_node_bb, net_node_bb);
            if let Some(v) = next_v {
                state.extended.next_villain_fcr.record(v);
            }
            if let Some(hf) = next_hf {
                state.extended.next_hero_fcr.record(hf);
            }
            if let Some(hb) = next_hb {
                state.extended.next_hero_bx.record(hb);
            }
            if let Some(slot) = strength_slot {
                let s = (slot as usize).min(H2N_STRENGTH_SLOTS - 1);
                state.extended.known_strength_count += 1;
                if is_weak_strength_slot(slot) {
                    state.extended.weak_count += 1;
                    state.extended.weak_ev_bb_sum += ev_node_bb;
                }
                state.extended.strength_counts[s] += 1;

                state.postflop_diagram.classified_count += 1;
                let cls_b = &mut state.postflop_diagram.classes[s];
                cls_b.count += 1;
                cls_b.ev_from_node_bb_sum += ev_node_bb;
                cls_b.net_bb_sum += net_bb;
                if req.max_sample_hands == 0 || cls_b.sample_hand_uids.len() < req.max_sample_hands {
                    cls_b.sample_hand_uids.push(hand.hand_uid);
                }
            } else {
                state.postflop_diagram.unclassified_count += 1;
            }
        }

        if should_size {
            for h in &mut state.hists {
                if let Some(bp) = h.basis.measure_bp(dec, hand.bb_units) {
                    h.record(
                        bp,
                        is_ai,
                        ev_node_bb,
                        net_bb,
                        strength_slot,
                        next_v,
                        next_hf,
                        next_hb,
                        hand.hand_uid,
                        req.max_sample_hands,
                    );
                }
            }
        }
        if track_facing_now {
            for fh in &mut state.facing_hists {
                if let Some(bp) = fh.basis.measure_facing_bp(dec, hand.bb_units) {
                    fh.record_facing(
                        bp,
                        dec.facing_allin,
                        matched,
                        dec.action,
                        ev_node_bb,
                        net_bb,
                        strength_slot,
                        hand.hand_uid,
                        req.max_sample_hands,
                    );
                }
            }
        }

        if let Some(cidx) = combo_opt {
            state.matrix.known_hands += 1;
            let cell = &mut state.matrix.cells[cidx as usize];
            cell.opps += 1;
            if matched {
                cell.actions += 1;
            }
            bump_action_counters(
                dec.action,
                is_ai,
                &mut cell.fold,
                &mut cell.check,
                &mut cell.call,
                &mut cell.bet_raise,
                &mut cell.allin,
            );
            cell.ev_bb_sum += ev_node_bb;
            cell.net_bb_sum += net_bb;
            if matched {
                cell.action_ev_bb_sum += ev_node_bb;
                cell.action_net_bb_sum += net_bb;
            }
            if req.max_sample_hands == 0 || cell.hand_uids.len() < req.max_sample_hands {
                cell.hand_uids.push(hand.hand_uid);
            }
        } else {
            state.matrix.unknown_hands += 1;
        }

        let dec_cat = if dec.street == Street::Preflop {
            None
        } else {
            resolve_postflop_category(hand, player, dec.street)
        };
        if let Some(cat) = dec_cat {
            state.categories.classified_count += 1;
            let cb = &mut state.categories.categories[cat as usize];
            cb.count += 1;
            if matched {
                cb.actions += 1;
            }
            bump_action_counters(
                dec.action,
                is_ai,
                &mut cb.fold,
                &mut cb.check,
                &mut cb.call,
                &mut cb.bet_raise,
                &mut cb.allin,
            );
            cb.ev_bb_sum += ev_node_bb;
            cb.net_bb_sum += net_bb;
            if matched {
                cb.action_ev_bb_sum += ev_node_bb;
                cb.action_net_bb_sum += net_bb;
            }
            if req.max_sample_hands == 0 || cb.sample_hand_uids.len() < req.max_sample_hands {
                cb.sample_hand_uids.push(hand.hand_uid);
            }
        } else {
            state.categories.unclassified_count += 1;
        }

        if !dd_emitted_for_hand {
            if let Some(dd_spec) = inline_dd {
                let set_ok = match dd_spec.set {
                    HandSet::Action => matched,
                    HandSet::Miss => !matched,
                    HandSet::Opportunity => true,
                };
                if set_ok && (!dd_spec.only_with_hole_cards || player.hole_len > 0) {
                    if state.can_skip_dd_entry(hand.timestamp_utc, hand.hand_uid) {
                        state.dd_matched_total += 1;
                    } else {
                        let own_bp = if matches!(dec.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn) {
                            dd_spec.sizing_basis.measure_bp(dec, hand.bb_units)
                        } else {
                            None
                        };
                        let facing_bp = if dec.to_call > 0 && dec.facing_aggr_bet_eff > 0 {
                            dd_spec.sizing_basis.measure_facing_bp(dec, hand.bb_units)
                        } else {
                            None
                        };
                        state.push_dd_candidate(
                            DrilldownEntry {
                                hand_uid: hand.hand_uid,
                                player_id: player.player_id,
                                segment_id: seg_id,
                                hand_local_idx: player.hand_local_idx,
                                seat_idx: player.seat_idx,
                                timestamp_utc: hand.timestamp_utc,
                                room: Room::from_u8(hand.room_id),
                                position: Position::from_u8(canonical_table_position(hand, player)),
                                hole_cards: player.hole_cards,
                                hole_len: player.hole_len,
                                combo_169: combo_opt,
                                postflop_category: dec_cat,
                                street: Some(dec.street),
                                action: Some(dec.action),
                                sizing_bp: None,
                                net_bb,
                                ev_net_bb,
                                ev_from_node_bb: ev_node_bb,
                                is_action: matched,
                                matched_stat_id: def.id.clone(),
                            },
                            own_bp,
                            facing_bp,
                        );
                    }
                    dd_emitted_for_hand = true;
                }
            }
        }
    }
}

/// Execute single-pass distribution inspection directly for a `PlainStatDef` (parallelized across `stats_pool()`).
pub fn compute_plain_cell_distribution(
    db: &Database,
    subject: &Subject,
    query: &QueryFilter,
    def: &PlainStatDef,
    req: &CellDistributionRequest,
) -> Result<CellDistribution> {
    let (dist, _) = compute_plain_cell_distribution_with_hands_cancellable(
        db,
        subject,
        query,
        def,
        req,
        None,
        &|| false,
    )?;
    Ok(dist)
}

/// Execute single-pass distribution inspection + optional inline drilldown collection for a `PlainStatDef`.
pub fn compute_plain_cell_distribution_with_hands(
    db: &Database,
    subject: &Subject,
    query: &QueryFilter,
    def: &PlainStatDef,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
) -> Result<(CellDistribution, Option<HandDrilldownResult>)> {
    compute_plain_cell_distribution_with_hands_cancellable(
        db,
        subject,
        query,
        def,
        req,
        inline_dd,
        &|| false,
    )
}

/// Cooperatively cancellable variant of [`compute_plain_cell_distribution_with_hands`].
#[allow(clippy::too_many_arguments)]
pub fn compute_plain_cell_distribution_with_hands_cancellable<F>(
    db: &Database,
    subject: &Subject,
    query: &QueryFilter,
    def: &PlainStatDef,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    is_cancelled: &F,
) -> Result<(CellDistribution, Option<HandDrilldownResult>)>
where
    F: Fn() -> bool + Sync,
{
    compute_plain_cell_distribution_with_hands_and_cache(
        db, subject, query, def, req, inline_dd, is_cancelled, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn scan_pool_dist_segments<F>(
    db: &Database,
    def: &PlainStatDef,
    batch: &CompiledBatch,
    global_filter: &crate::query::CompiledFilter,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    dd_cap: usize,
    fast: &DistFastCtx,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
    has_overlays: bool,
    req_pf_flags: u64,
    req_min_board: u8,
    req_pos_mask: u16,
    cancel_flag: &AtomicBool,
    is_cancelled: &F,
) -> Result<DistState>
where
    F: Fn() -> bool + Sync,
{
    let track_facing = fast.track_facing;
    let allin_mode = global_filter.allin_mode;
    let overlays = db.card_overlay_view();
    let mut live_segs: Vec<&SegmentReader> = Vec::new();
    for seg in db.segments() {
        let hdr = seg.header();
        if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
            continue;
        }
        if !global_filter.segment_may_match(hdr) {
            continue;
        }
        live_segs.push(seg);
    }
    if live_segs.is_empty() {
        return Ok(DistState::new(req, dd_cap, track_facing));
    }

    let replay_opts = batch.replay_opts_for_filter(global_filter);
    let is_selective = (req_pf_flags != 0
        || req_min_board != 0
        || (req_pos_mask != 0 && req_pos_mask.count_ones() <= 2))
        && live_segs.len() >= 2;

    if is_selective {
        let sub_split = live_segs.len() < stats_pool().current_num_threads().saturating_mul(2);
        return stats_pool().install(|| {
            live_segs
                .par_iter()
                .try_fold(
                    || {
                        (
                            DistState::new(req, dd_cap, track_facing),
                            MultiSeatScratch::new(),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                            Vec::<PlayerHandRec>::new(),
                        )
                    },
                    |(
                        mut local_st,
                        mut multi,
                        mut blk_buf,
                        mut raw_chunk,
                        mut matched_recs,
                    ),
                     &seg|
                     -> Result<_> {
                        if poll_cancel(cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let seg_id = seg.header().segment_id;
                        let hands = seg.hands();
                        let sidecar = fast.open_sidecar(seg);
                        matched_recs.clear();
                        let mut cancelled = false;
                        seg.for_each_player_block_bulk_cancellable(
                            Some(cancel_flag),
                            &mut blk_buf,
                            &mut raw_chunk,
                            |blk| {
                                if cancelled || poll_cancel(cancel_flag, is_cancelled) {
                                    cancelled = true;
                                    return;
                                }
                                for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                    if (idx_b & 255) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                                        cancelled = true;
                                        return;
                                    }
                                    if (raw_rec.preflop_flags & req_pf_flags) != req_pf_flags {
                                        continue;
                                    }
                                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                        continue;
                                    }
                                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                        continue;
                                    };
                                    if hand.board_lens[0] < req_min_board {
                                        continue;
                                    }
                                    if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                        continue;
                                    }
                                    if req_pos_mask != 0
                                        && ((1u16 << (canonical_hero_position(hand, &raw_rec) & 15))
                                            & req_pos_mask)
                                            == 0
                                    {
                                        continue;
                                    }
                                    if has_overlays {
                                        if !global_filter.matches_hand_non_card(hand, &raw_rec) {
                                            continue;
                                        }
                                    } else if !global_filter.matches_hand(hand, &raw_rec) {
                                        continue;
                                    }
                                    let mut rec = raw_rec;
                                    if has_overlays {
                                        overlays.apply(&mut rec);
                                        if !global_filter.matches_hand(hand, &rec) {
                                            continue;
                                        }
                                    }
                                    if !dist_hand_precheck(hand, &rec, def, batch, global_filter) {
                                        continue;
                                    }
                                    // Zero-replay sidecar / preflop-flag pre-eval: drops non-opps & evaluates misses without Zstd!
                                    if try_eval_dist_without_replay(
                                        seg_id,
                                        hand,
                                        &rec,
                                        def,
                                        replay_opts,
                                        fast,
                                        sidecar.as_ref(),
                                        allin_mode,
                                        req,
                                        inline_dd,
                                        &mut local_st,
                                    ) {
                                        continue;
                                    }
                                    matched_recs.push(rec);
                                }
                            },
                        )?;
                        if cancelled {
                            return Err(StatsError::Cancelled);
                        }
                        if matched_recs.is_empty() {
                            return Ok((
                                local_st,
                                multi,
                                blk_buf,
                                raw_chunk,
                                matched_recs,
                            ));
                        }
                        matched_recs.sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
                        let eval_slice = |slice: &[PlayerHandRec],
                                          multi: &mut MultiSeatScratch,
                                          st: &mut DistState|
                         -> Result<()> {
                            if slice.is_empty() {
                                return Ok(());
                            }
                            let last_b_idx =
                                seg.event_block_for_hand_idx(slice.last().unwrap().hand_local_idx);
                            let mut ev_cursor = EventSuperchunkCursor::new(seg);
                            let mut i = 0usize;
                            let mut groups = 0usize;
                            while i < slice.len() {
                                if (groups & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                                    return Err(StatsError::Cancelled);
                                }
                                groups += 1;
                                let h_local = slice[i].hand_local_idx;
                                let mut j = i + 1;
                                while j < slice.len() && slice[j].hand_local_idx == h_local {
                                    j += 1;
                                }
                                let hand = &hands[h_local as usize];
                                let ev_slice = ev_cursor.read_for_hand(
                                    hand,
                                    h_local,
                                    slice.len() - i,
                                    last_b_idx,
                                    || poll_cancel(cancel_flag, is_cancelled),
                                )?;
                                eval_dist_prechecked_seats_multi_or_single(
                                    seg_id,
                                    hand,
                                    &slice[i..j],
                                    ev_slice,
                                    def,
                                    batch,
                                    global_filter,
                                    replay_opts,
                                    req,
                                    inline_dd,
                                    multi,
                                    st,
                                );
                                i = j;
                            }
                            Ok(())
                        };
                        if sub_split && matched_recs.len() >= 4_096 {
                            let target = (matched_recs.len() / 4).clamp(512, 4_096);
                            let mut ranges = Vec::new();
                            let mut s = 0usize;
                            while s < matched_recs.len() {
                                let mut e = (s + target).min(matched_recs.len());
                                if e < matched_recs.len() {
                                    let b = seg.event_block_for_hand_idx(
                                        matched_recs[e - 1].hand_local_idx,
                                    );
                                    while e < matched_recs.len()
                                        && seg.event_block_for_hand_idx(
                                            matched_recs[e].hand_local_idx,
                                        ) == b
                                    {
                                        e += 1;
                                    }
                                }
                                ranges.push((s, e));
                                s = e;
                            }
                            let sub_st = ranges
                                .into_par_iter()
                                .try_fold(
                                    || {
                                        (
                                            DistState::new(req, dd_cap, track_facing),
                                            MultiSeatScratch::new(),
                                        )
                                    },
                                    |(mut st, mut m), (rs, re)| -> Result<_> {
                                        eval_slice(&matched_recs[rs..re], &mut m, &mut st)?;
                                        Ok((st, m))
                                    },
                                )
                                .map(|res| res.map(|(s, _)| s))
                                .try_reduce(
                                    || DistState::new(req, dd_cap, track_facing),
                                    |mut a, b| {
                                        a.merge(&b, req.max_sample_hands);
                                        Ok(a)
                                    },
                                )?;
                            local_st.merge(&sub_st, req.max_sample_hands);
                        } else {
                            eval_slice(&matched_recs, &mut multi, &mut local_st)?;
                        }
                        Ok((
                            local_st,
                            multi,
                            blk_buf,
                            raw_chunk,
                            matched_recs,
                        ))
                    },
                )
                .map(|res| res.map(|(s, _, _, _, _)| s))
                .try_reduce(
                    || DistState::new(req, dd_cap, track_facing),
                    |mut a, b| {
                        a.merge(&b, req.max_sample_hands);
                        Ok(a)
                    },
                )
        });
    }

    let mut normal_segs: Vec<&SegmentReader> = Vec::new();
    let mut fallback_segs: Vec<&SegmentReader> = Vec::new();
    for seg in live_segs {
        if seg.header().n_player_hands <= POOL_NORMAL_SEG_MAX_PH {
            normal_segs.push(seg);
        } else {
            fallback_segs.push(seg);
        }
    }
    if normal_segs.len() == 1
        && !fast.probe_sidecar
        && req_pf_flags == 0
        && req_min_board == 0
        && normal_segs[0].hand_players_index().is_some()
    {
        fallback_segs.push(normal_segs.pop().unwrap());
    }

    let mut st = DistState::new(req, dd_cap, track_facing);

    if !normal_segs.is_empty() {
        // Wave 4 2-stage flat-parallel Pool distribution scan:
        // - Stage 1 (parallel per segment): stream `player_hands.zst` with ZERO 59 MB/seg dense
        //   `hand_order_players` allocation, evaluate sidecar/cold fast paths inline, and collect
        //   ONLY compact sorted `replay_recs` for seats that still require `events.zst`.
        // - Stage 2 (flat multi-core Rayon worklist across ALL segments' `replay_recs`, aligned to
        //   event-block boundaries): 0.00 ms when sidecars handled 100% of seats; otherwise full
        //   core utilization with zero straggler tail and zero duplicate block decompression.
        let stage1_results: Vec<(DistState, &SegmentReader, Vec<PlayerHandRec>)> =
            stats_pool().install(|| {
                normal_segs
                    .par_iter()
                    .map(|&seg| -> Result<(DistState, &SegmentReader, Vec<PlayerHandRec>)> {
                        if poll_cancel(cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let mut local_st = DistState::new(req, dd_cap, track_facing);
                        let seg_id = seg.header().segment_id;
                        let hands = seg.hands();
                        if hands.is_empty() {
                            return Ok((local_st, seg, Vec::new()));
                        }
                        let sidecar = fast.open_sidecar(seg);
                        let mut blk_buf: Vec<PlayerHandRec> = Vec::new();
                        let mut raw_chunk: Vec<u8> = Vec::new();
                        let mut replay_recs: Vec<PlayerHandRec> = Vec::new();
                        let mut cancelled = false;
                        seg.for_each_player_block_bulk_cancellable(
                            Some(cancel_flag),
                            &mut blk_buf,
                            &mut raw_chunk,
                            |blk| {
                                if cancelled || poll_cancel(cancel_flag, is_cancelled) {
                                    cancelled = true;
                                    return;
                                }
                                for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                    if (idx_b & 255) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                                        cancelled = true;
                                        return;
                                    }
                                    if (raw_rec.preflop_flags & req_pf_flags) != req_pf_flags {
                                        continue;
                                    }
                                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                        continue;
                                    }
                                    let h_local = raw_rec.hand_local_idx as usize;
                                    let Some(hand) = hands.get(h_local) else {
                                        continue;
                                    };
                                    if hand.board_lens[0] < req_min_board {
                                        continue;
                                    }
                                    if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                        continue;
                                    }
                                    if req_pos_mask != 0
                                        && ((1u16 << (canonical_hero_position(hand, &raw_rec) & 15))
                                            & req_pos_mask)
                                            == 0
                                    {
                                        continue;
                                    }
                                    if has_overlays {
                                        if !global_filter.matches_hand_non_card(hand, &raw_rec) {
                                            continue;
                                        }
                                    } else if !global_filter.matches_hand(hand, &raw_rec) {
                                        continue;
                                    }
                                    let mut rec = raw_rec;
                                    if has_overlays {
                                        overlays.apply(&mut rec);
                                    }
                                    if !dist_hand_precheck(hand, &rec, def, batch, global_filter) {
                                        continue;
                                    }
                                    if try_eval_dist_without_replay(
                                        seg_id,
                                        hand,
                                        &rec,
                                        def,
                                        replay_opts,
                                        fast,
                                        sidecar.as_ref(),
                                        allin_mode,
                                        req,
                                        inline_dd,
                                        &mut local_st,
                                    ) {
                                        continue;
                                    }
                                    replay_recs.push(rec);
                                }
                            },
                        )?;
                        if cancelled {
                            return Err(StatsError::Cancelled);
                        }
                        if replay_recs.len() > 1 {
                            replay_recs
                                .sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
                        }
                        Ok((local_st, seg, replay_recs))
                    })
                    .collect::<Result<Vec<_>>>()
            })?;

        let mut pending_replays: Vec<(&SegmentReader, Vec<PlayerHandRec>)> = Vec::new();
        let mut total_replay_recs = 0usize;
        for (part_st, seg, recs) in stage1_results {
            st.merge(&part_st, req.max_sample_hands);
            if !recs.is_empty() {
                total_replay_recs += recs.len();
                pending_replays.push((seg, recs));
            }
        }

        if !pending_replays.is_empty() {
            let target_tasks = (stats_pool().current_num_threads() * 4).max(1);
            let target_slice = (total_replay_recs / target_tasks).clamp(256, 4_096);
            let mut replay_tasks: Vec<(usize, usize, usize)> = Vec::new();
            for (p_idx, (seg, recs)) in pending_replays.iter().enumerate() {
                let mut s = 0usize;
                while s < recs.len() {
                    let mut e = (s + target_slice).min(recs.len());
                    if e < recs.len() {
                        let b = seg.event_block_for_hand_idx(recs[e - 1].hand_local_idx);
                        while e < recs.len()
                            && seg.event_block_for_hand_idx(recs[e].hand_local_idx) == b
                        {
                            e += 1;
                        }
                    }
                    replay_tasks.push((p_idx, s, e));
                    s = e;
                }
            }

            let stage2_st = stats_pool().install(|| {
                replay_tasks
                    .into_par_iter()
                    .try_fold(
                        || (DistState::new(req, dd_cap, track_facing), MultiSeatScratch::new()),
                        |(mut local_st, mut multi), (p_idx, rs, re)| -> Result<_> {
                            let (seg, ref recs) = pending_replays[p_idx];
                            let slice = &recs[rs..re];
                            if slice.is_empty() {
                                return Ok((local_st, multi));
                            }
                            let seg_id = seg.header().segment_id;
                            let hands = seg.hands();
                            let mut super_cursor = EventSuperchunkCursor::new(seg);
                            let last_b =
                                seg.event_block_for_hand_idx(slice.last().unwrap().hand_local_idx);
                            let total_len = slice.len();
                            let mut idx_r = 0usize;
                            while idx_r < total_len {
                                if (idx_r & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                                    return Err(StatsError::Cancelled);
                                }
                                let h_local = slice[idx_r].hand_local_idx;
                                let mut group_end = idx_r + 1;
                                while group_end < total_len
                                    && slice[group_end].hand_local_idx == h_local
                                {
                                    group_end += 1;
                                }
                                let Some(hand) = hands.get(h_local as usize) else {
                                    idx_r = group_end;
                                    continue;
                                };
                                let ev_slice = super_cursor.read_for_hand(
                                    hand,
                                    h_local,
                                    total_len.saturating_sub(group_end),
                                    last_b,
                                    || poll_cancel(cancel_flag, is_cancelled),
                                )?;
                                eval_dist_prechecked_seats_multi_or_single(
                                    seg_id,
                                    hand,
                                    &slice[idx_r..group_end],
                                    ev_slice,
                                    def,
                                    batch,
                                    global_filter,
                                    replay_opts,
                                    req,
                                    inline_dd,
                                    &mut multi,
                                    &mut local_st,
                                );
                                idx_r = group_end;
                            }
                            Ok((local_st, multi))
                        },
                    )
                    .map(|res| res.map(|(s, _)| s))
                    .try_reduce(
                        || DistState::new(req, dd_cap, track_facing),
                        |mut a, b| {
                            a.merge(&b, req.max_sample_hands);
                            Ok(a)
                        },
                    )
            })?;
            st.merge(&stage2_st, req.max_sample_hands);
        }
    }

    let mut players_buf_reuse: Vec<PlayerHandRec> = Vec::new();
    for seg in fallback_segs {
        if poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        let seg_id = seg.header().segment_id;
        let hands = seg.hands();
        let sidecar = fast.open_sidecar(seg);
        if let Some((hp_offsets, hp_positions)) = seg.hand_players_index() {
            let players_len = seg.read_all_player_hands_into_cancellable(
                Some(cancel_flag),
                &mut players_buf_reuse,
            )?;
            let players_buf = &players_buf_reuse[..players_len];
            let n_blocks = seg.event_block_count();
            if n_blocks == 0 || players_buf.is_empty() {
                continue;
            }
            let is_v2 = seg.is_v2();
            let target_tasks = (stats_pool().current_num_threads() * 2).max(1);
            let chunk_sz = if n_blocks <= 32 {
                1
            } else {
                (n_blocks / target_tasks).clamp(1, POOL_EVENT_SUPERCHUNK_BLOCKS)
            };
            let chunk_ranges: Vec<(usize, usize)> = (0..n_blocks)
                .step_by(chunk_sz)
                .map(|s| (s, (s + chunk_sz).min(n_blocks)))
                .collect();

            let eval_block_range = |(
                local_st,
                multi,
                ev_raw_buf,
                ev_buf,
                targets_buf,
                eligible_buf,
            ): &mut (
                DistState,
                MultiSeatScratch,
                Vec<u8>,
                Vec<EventV2Rec>,
                Vec<PlayerHandRec>,
                Vec<PlayerHandRec>,
            ),
                                    w_start: usize,
                                    w_end: usize|
             -> Result<()> {
                let mut super_info: Option<(usize, u64, usize)> = None;
                for blk_idx in w_start..w_end {
                    if poll_cancel(cancel_flag, is_cancelled) {
                        return Err(StatsError::Cancelled);
                    }
                    let Some((h_start, h_end)) = seg.event_block_hand_range(blk_idx) else {
                        continue;
                    };
                    let mut blk_loaded = false;
                    let mut base_ev_off = 0u64;
                    let mut ev_len = 0usize;
                    for h_idx in h_start..h_end {
                        if ((h_idx - h_start) & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let hand = &hands[h_idx];
                        if has_tombstones && tombstoned.contains(&hand.upload_id) {
                            continue;
                        }
                        if hand.board_lens[0] < req_min_board {
                            continue;
                        }
                        let p_start = hp_offsets[h_idx] as usize;
                        let p_end = hp_offsets[h_idx + 1] as usize;
                        targets_buf.clear();
                        for &pos in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                            let Some(&raw_rec) = players_buf.get(pos as usize) else {
                                continue;
                            };
                            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                continue;
                            }
                            if (raw_rec.preflop_flags & req_pf_flags) != req_pf_flags {
                                continue;
                            }
                            if req_pos_mask != 0
                                && ((1u16 << (canonical_hero_position(hand, &raw_rec) & 15))
                                    & req_pos_mask)
                                    == 0
                            {
                                continue;
                            }
                            if !global_filter.matches_hand_non_card(hand, &raw_rec) {
                                continue;
                            }
                            let mut rec = raw_rec;
                            if has_overlays {
                                overlays.apply(&mut rec);
                            }
                            if dist_hand_precheck(hand, &rec, def, batch, global_filter)
                                && !try_eval_dist_without_replay(
                                    seg_id,
                                    hand,
                                    &rec,
                                    def,
                                    replay_opts,
                                    fast,
                                    sidecar.as_ref(),
                                    allin_mode,
                                    req,
                                    inline_dd,
                                    local_st,
                                )
                            {
                                targets_buf.push(rec);
                            }
                        }
                        if targets_buf.is_empty() {
                            continue;
                        }
                        let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                            &[]
                        } else if !is_v2 {
                            seg.hand_events(hand)
                        } else {
                            if !blk_loaded {
                                if poll_cancel(cancel_flag, is_cancelled) {
                                    return Err(StatsError::Cancelled);
                                }
                                let in_super = super_info.is_some_and(|(e, _, _)| blk_idx < e);
                                let loaded = if in_super {
                                    let (_, base_off, raw_len) = super_info.unwrap();
                                    seg.decompress_event_block_from_superchunk(
                                        blk_idx,
                                        base_off,
                                        &ev_raw_buf[..raw_len],
                                        ev_buf,
                                    )?
                                } else if w_end - blk_idx >= 2 {
                                    if let Some((actual_end, base_off, raw_len)) = seg
                                        .read_event_superchunk_raw(
                                            blk_idx,
                                            w_end - blk_idx,
                                            ev_raw_buf,
                                        )?
                                    {
                                        if blk_idx < actual_end {
                                            super_info = Some((actual_end, base_off, raw_len));
                                            seg.decompress_event_block_from_superchunk(
                                                blk_idx,
                                                base_off,
                                                &ev_raw_buf[..raw_len],
                                                ev_buf,
                                            )?
                                        } else {
                                            super_info = None;
                                            seg.read_event_block_into(blk_idx, ev_buf)?
                                        }
                                    } else {
                                        super_info = None;
                                        seg.read_event_block_into(blk_idx, ev_buf)?
                                    }
                                } else {
                                    super_info = None;
                                    seg.read_event_block_into(blk_idx, ev_buf)?
                                };
                                if let Some((_, _, boff, len)) = loaded {
                                    base_ev_off = boff;
                                    ev_len = len;
                                }
                                blk_loaded = true;
                            }
                            let rs = hand.event_offset.saturating_sub(base_ev_off) as usize;
                            let re = rs.saturating_add(hand.event_count as usize);
                            ev_buf[..ev_len].get(rs..re).unwrap_or(&[])
                        };
                        eval_dist_seats_multi_or_single(
                            seg_id,
                            hand,
                            targets_buf,
                            ev_slice,
                            def,
                            batch,
                            global_filter,
                            replay_opts,
                            req,
                            inline_dd,
                            multi,
                            local_st,
                            eligible_buf,
                        );
                    }
                }
                Ok(())
            };

            let seg_st = if chunk_ranges.len() > 1 {
                stats_pool().install(|| {
                    chunk_ranges
                        .into_par_iter()
                        .try_fold(
                            || {
                                (
                                    DistState::new(req, dd_cap, track_facing),
                                    MultiSeatScratch::new(),
                                    Vec::<u8>::new(),
                                    Vec::<EventV2Rec>::new(),
                                    Vec::<PlayerHandRec>::with_capacity(16),
                                    Vec::<PlayerHandRec>::with_capacity(16),
                                )
                            },
                            |mut state, (w_start, w_end)| -> Result<_> {
                                eval_block_range(&mut state, w_start, w_end)?;
                                Ok(state)
                            },
                        )
                        .map(|res| res.map(|(s, _, _, _, _, _)| s))
                        .try_reduce(
                            || DistState::new(req, dd_cap, track_facing),
                            |mut a, b| {
                                a.merge(&b, req.max_sample_hands);
                                Ok(a)
                            },
                        )
                })?
            } else {
                let mut state = (
                    DistState::new(req, dd_cap, track_facing),
                    MultiSeatScratch::new(),
                    Vec::<u8>::new(),
                    Vec::<EventV2Rec>::new(),
                    Vec::<PlayerHandRec>::with_capacity(16),
                    Vec::<PlayerHandRec>::with_capacity(16),
                );
                eval_block_range(&mut state, 0, n_blocks)?;
                state.0
            };
            st.merge(&seg_st, req.max_sample_hands);
        } else {
            let mut scratch = HandScratch::new();
            let players_len = seg.read_all_player_hands_into_cancellable(
                Some(cancel_flag),
                &mut players_buf_reuse,
            )?;
            let mut legacy_cancelled = false;
            for (idx_r, &raw_rec) in players_buf_reuse[..players_len].iter().enumerate() {
                if (idx_r & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                    legacy_cancelled = true;
                    break;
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
                if !global_filter.matches_hand_non_card(hand, &raw_rec) {
                    continue;
                }
                let mut rec = raw_rec;
                if has_overlays {
                    overlays.apply(&mut rec);
                }
                if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                    continue;
                }
                seg.with_hand_events(hand, |events| {
                    eval_dist_hand(
                        seg_id,
                        hand,
                        &rec,
                        events,
                        def,
                        batch,
                        global_filter,
                        req,
                        inline_dd,
                        &mut scratch,
                        &mut st,
                    );
                });
            }
            if legacy_cancelled {
                return Err(StatsError::Cancelled);
            }
        }
    }

    Ok(st)
}

#[allow(clippy::too_many_arguments)]
fn compute_plain_cell_distribution_with_hands_and_cache<F>(
    db: &Database,
    subject: &Subject,
    query: &QueryFilter,
    def: &PlainStatDef,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    is_cancelled: &F,
    cache: Option<&PlayerEventCache>,
) -> Result<(CellDistribution, Option<HandDrilldownResult>)>
where
    F: Fn() -> bool + Sync,
{
    if is_cancelled() {
        return Err(StatsError::Cancelled);
    }
    let batch = CompiledBatch::compile(std::slice::from_ref(def));
    let replay_cache = match subject {
        Subject::SinglePlayer(id) => cache.map(|c| (c, *id)),
        _ => None,
    };
    let global_filter = query.compile(subject);
    let tombstoned = load_tombstoned_set(db)?;
    let has_tombstones = !tombstoned.is_empty();
    let has_overlays = db_has_live_overlays(db);
    let cancel_flag = AtomicBool::new(false);
    let dd_cap = inline_dd.map_or(0, InlineDrilldownSpec::retain_cap);

    let req_pf_flags: u64 = {
        let mut m = 0u64;
        match def.scope {
            StatScope::Flop => m |= pf_flags::SAW_FLOP,
            StatScope::Turn => m |= pf_flags::SAW_TURN,
            StatScope::River => m |= pf_flags::SAW_RIVER,
            StatScope::Postflop => m |= pf_flags::SAW_FLOP,
            _ => {}
        }
        if (batch.first_req_dec_tags & (DTAG_IS_PFA | DTAG_HERO_PFR)) != 0 {
            m |= pf_flags::PFR;
        }
        if (batch.first_req_dec_tags & DTAG_HERO_VPIP) != 0 {
            m |= pf_flags::VPIP;
        }
        // Note: match `vm.rs` & `drilldown.rs` — do NOT add `DTAG_SAW_FLOP/TURN/RIVER` into pre-replay
        // `req_pf_flags`, because `pf_flags::SAW_*` is unset on preflop/flop/turn all-in runouts.
        m
    };
    let req_min_board: u8 = batch.replay_min_board_len;
    let req_pos_mask: u16 = batch.first_req_pos_mask;

    let facing_mode = determine_facing_hist_mode(def, req, inline_dd);
    let initial_track_facing = facing_mode == FacingHistMode::AlwaysTrack;

    let run_dist_pass = |track_facing: bool| -> Result<DistState> {
        let fast = DistFastCtx::build(
            db,
            def,
            &batch,
            &global_filter,
            req,
            inline_dd,
            has_overlays,
            track_facing,
        );
        let allin_mode = global_filter.allin_mode;
        match subject.explicit_members() {
            Some(members) => {
                // Fast pre-decompression batch scan grouped BY SEGMENT:
                // - Each 4,096-rec `player_hands.zst` block decompressed AT MOST ONCE per segment
                // - Zero-replay `decisions_hot.bin` (+ `decisions_ev.bin`) & preflop-flag fast paths
                // - 64-block `EventSuperchunkCursor` when `replay_cache.is_none()` (64x fewer OS syscalls)
                // - Multi-seat single-pass `MultiSeatScratch` replay when >=2 alias/cohort members share a hand
                let overlays = db.card_overlay_view();
                let replay_opts = batch.replay_opts_for_filter(&global_filter);
                let seg_groups = collect_seg_groups_from_slice(
                    db.segments(),
                    &members,
                    &global_filter,
                    has_tombstones,
                    &tombstoned,
                );

                let eval_explicit_dist_slice = |seg_id: u32,
                                                seg: &SegmentReader,
                                                hands: &[HandRec],
                                                slice: &[PlayerHandRec],
                                                multi_member: bool,
                                                sidecar: Option<&SegmentDecisionsSidecar>,
                                                multi: &mut MultiSeatScratch,
                                                ev_buf: &mut Vec<EventV2Rec>,
                                                st: &mut DistState|
                 -> Result<()> {
                    let use_superchunk = replay_cache.is_none();
                    let mut super_cursor = use_superchunk.then(|| EventSuperchunkCursor::new(seg));
                    let mut legacy_cursor =
                        (!use_superchunk).then(|| EventCursor::new(seg, ev_buf, replay_cache));
                    let last_b = slice
                        .last()
                        .map_or(0, |r| seg.event_block_for_hand_idx(r.hand_local_idx));
                    let total_len = slice.len();
                    let mut seat_recs: Vec<PlayerHandRec> = Vec::with_capacity(8);

                    let mut idx_r = 0usize;
                    while idx_r < total_len {
                        if (idx_r & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let h_local = slice[idx_r].hand_local_idx;
                        let mut group_end = idx_r + 1;
                        if multi_member {
                            while group_end < total_len && slice[group_end].hand_local_idx == h_local {
                                group_end += 1;
                            }
                        }
                        let Some(hand) = hands.get(h_local as usize) else {
                            idx_r = group_end;
                            continue;
                        };
                        seat_recs.clear();
                        for &raw_rec in &slice[idx_r..group_end] {
                            let mut rec = raw_rec;
                            if has_overlays {
                                overlays.apply(&mut rec);
                                if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                    continue;
                                }
                            }
                            if !dist_hand_precheck(hand, &rec, def, &batch, &global_filter) {
                                continue;
                            }
                            if try_eval_dist_without_replay(
                                seg_id,
                                hand,
                                &rec,
                                def,
                                replay_opts,
                                &fast,
                                sidecar,
                                allin_mode,
                                req,
                                inline_dd,
                                st,
                            ) {
                                continue;
                            }
                            seat_recs.push(rec);
                        }
                        if seat_recs.is_empty() {
                            idx_r = group_end;
                            continue;
                        }
                        let ev_slice: &[EventV2Rec] = if let Some(ref mut sc) = super_cursor {
                            sc.read_for_hand(
                                hand,
                                h_local,
                                total_len.saturating_sub(group_end),
                                last_b,
                                || poll_cancel(&cancel_flag, is_cancelled),
                            )?
                        } else {
                            legacy_cursor
                                .as_mut()
                                .unwrap()
                                .read(h_local, || poll_cancel(&cancel_flag, is_cancelled))?
                        };
                        if seat_recs.len() == 1 {
                            let rec = &seat_recs[0];
                            multi.scratch.replay_with_opts(hand, rec, ev_slice, replay_opts);
                            eval_dist_replayed_hand(
                                seg_id,
                                hand,
                                rec,
                                ev_slice,
                                def,
                                &batch,
                                &global_filter,
                                replay_opts,
                                req,
                                inline_dd,
                                &multi.scratch,
                                st,
                            );
                        } else {
                            eval_dist_prechecked_seats_multi_or_single(
                                seg_id,
                                hand,
                                &seat_recs,
                                ev_slice,
                                def,
                                &batch,
                                &global_filter,
                                replay_opts,
                                req,
                                inline_dd,
                                multi,
                                st,
                            );
                        }
                        idx_r = group_end;
                    }
                    Ok(())
                };

                if seg_groups.is_empty() {
                    Ok(DistState::new(req, dd_cap, track_facing))
                } else if seg_groups.len() <= 8 {
                    let mut total_st = DistState::new(req, dd_cap, track_facing);
                    for (seg, seg_members) in seg_groups {
                        if poll_cancel(&cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let seg_id = seg.header().segment_id;
                        let hands = seg.hands();
                        let sidecar = fast.open_sidecar(seg);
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
                                if hand.board_lens[0] < req_min_board {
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
                                if req_pos_mask != 0
                                    && ((1u16 << (canonical_hero_position(hand, raw_rec) & 15))
                                        & req_pos_mask)
                                        == 0
                                {
                                    return false;
                                }
                                if has_overlays {
                                    if !global_filter.matches_hand_non_card(hand, raw_rec) {
                                        return false;
                                    }
                                } else if !global_filter.matches_hand(hand, raw_rec) {
                                    return false;
                                }
                                true
                            },
                        )?;
                        if recs.is_empty() {
                            continue;
                        }
                        let multi_member = seg_members.len() > 1;
                        if multi_member {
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
                        if recs.len() >= 512 {
                            let target = (recs.len() / 64).clamp(128, 2_048);
                            let mut ranges: Vec<(usize, usize)> = Vec::new();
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
                                                DistState::new(req, dd_cap, track_facing),
                                                MultiSeatScratch::new(),
                                                Vec::<EventV2Rec>::new(),
                                            )
                                        },
                                        |(mut st, mut multi, mut ev_buf), (rs, re)| -> Result<_> {
                                            eval_explicit_dist_slice(
                                                seg_id,
                                                seg,
                                                hands,
                                                &recs[rs..re],
                                                multi_member,
                                                sidecar.as_ref(),
                                                &mut multi,
                                                &mut ev_buf,
                                                &mut st,
                                            )?;
                                            Ok((st, multi, ev_buf))
                                        },
                                    )
                                    .map(|res| res.map(|(s, _, _)| s))
                                    .try_reduce(
                                        || DistState::new(req, dd_cap, track_facing),
                                        |mut a, b| {
                                            a.merge(&b, req.max_sample_hands);
                                            Ok(a)
                                        },
                                    )
                            })?;
                            total_st.merge(&seg_st, req.max_sample_hands);
                        } else {
                            let mut multi = MultiSeatScratch::new();
                            let mut ev_buf: Vec<EventV2Rec> = Vec::new();
                            eval_explicit_dist_slice(
                                seg_id,
                                seg,
                                hands,
                                &recs,
                                multi_member,
                                sidecar.as_ref(),
                                &mut multi,
                                &mut ev_buf,
                                &mut total_st,
                            )?;
                        }
                    }
                    Ok(total_st)
                } else {
                    let sub_split =
                        seg_groups.len() < stats_pool().current_num_threads().saturating_mul(2);
                    stats_pool().install(|| {
                        seg_groups
                            .into_par_iter()
                            .try_fold(
                                || {
                                    (
                                        DistState::new(req, dd_cap, track_facing),
                                        MultiSeatScratch::new(),
                                        Vec::<EventV2Rec>::new(),
                                    )
                                },
                                |(mut st, mut multi, mut ev_buf), (seg, seg_members)| -> Result<_> {
                                    if poll_cancel(&cancel_flag, is_cancelled) {
                                        return Err(StatsError::Cancelled);
                                    }
                                    let seg_id = seg.header().segment_id;
                                    let hands = seg.hands();
                                    let sidecar = fast.open_sidecar(seg);
                                    let mut recs = seg.read_multi_player_hands_ephemeral_cancellable(
                                        &seg_members,
                                        req_pf_flags,
                                        false,
                                        Some(&cancel_flag),
                                        |raw_rec, min_ts, max_ts| {
                                            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                                return false;
                                            }
                                            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                                return false;
                                            };
                                            if hand.board_lens[0] < req_min_board {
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
                                            if req_pos_mask != 0
                                                && ((1u16 << (canonical_hero_position(hand, raw_rec) & 15))
                                                    & req_pos_mask)
                                                    == 0
                                            {
                                                return false;
                                            }
                                            if has_overlays {
                                                if !global_filter.matches_hand_non_card(hand, raw_rec) {
                                                    return false;
                                                }
                                            } else if !global_filter.matches_hand(hand, raw_rec) {
                                                return false;
                                            }
                                            true
                                        },
                                    )?;
                                    if recs.is_empty() {
                                        return Ok((st, multi, ev_buf));
                                    }
                                    let multi_member = seg_members.len() > 1;
                                    if multi_member {
                                        recs.sort_unstable_by_key(|r| {
                                            (r.hand_local_idx, r.player_id, r.seat_idx)
                                        });
                                        recs.dedup_by_key(|r| {
                                            (r.hand_local_idx, r.player_id, r.seat_idx)
                                        });
                                    }
                                    if sub_split && recs.len() >= 4_096 {
                                        let target = (recs.len() / 4).clamp(1_024, 8_192);
                                        let mut ranges: Vec<(usize, usize)> = Vec::new();
                                        let mut s = 0usize;
                                        while s < recs.len() {
                                            let mut e = (s + target).min(recs.len());
                                            if e < recs.len() {
                                                let b = seg.event_block_for_hand_idx(
                                                    recs[e - 1].hand_local_idx,
                                                );
                                                while e < recs.len()
                                                    && seg.event_block_for_hand_idx(
                                                        recs[e].hand_local_idx,
                                                    ) == b
                                                {
                                                    e += 1;
                                                }
                                            }
                                            ranges.push((s, e));
                                            s = e;
                                        }
                                        let seg_st = ranges
                                            .into_par_iter()
                                            .try_fold(
                                                || {
                                                    (
                                                        DistState::new(req, dd_cap, track_facing),
                                                        MultiSeatScratch::new(),
                                                        Vec::<EventV2Rec>::new(),
                                                    )
                                                },
                                                |(mut sub_st, mut sub_m, mut sub_ev), (rs, re)| -> Result<_> {
                                                    eval_explicit_dist_slice(
                                                        seg_id,
                                                        seg,
                                                        hands,
                                                        &recs[rs..re],
                                                        multi_member,
                                                        sidecar.as_ref(),
                                                        &mut sub_m,
                                                        &mut sub_ev,
                                                        &mut sub_st,
                                                    )?;
                                                    Ok((sub_st, sub_m, sub_ev))
                                                },
                                            )
                                            .map(|res| res.map(|(s, _, _)| s))
                                            .try_reduce(
                                                || DistState::new(req, dd_cap, track_facing),
                                                |mut a, b| {
                                                    a.merge(&b, req.max_sample_hands);
                                                    Ok(a)
                                                },
                                            )?;
                                        st.merge(&seg_st, req.max_sample_hands);
                                    } else {
                                        eval_explicit_dist_slice(
                                            seg_id,
                                            seg,
                                            hands,
                                            &recs,
                                            multi_member,
                                            sidecar.as_ref(),
                                            &mut multi,
                                            &mut ev_buf,
                                            &mut st,
                                        )?;
                                    }
                                    Ok((st, multi, ev_buf))
                                },
                            )
                            .map(|res| res.map(|(s, _, _)| s))
                            .try_reduce(
                                || DistState::new(req, dd_cap, track_facing),
                                |mut a, b| {
                                    a.merge(&b, req.max_sample_hands);
                                    Ok(a)
                                },
                            )
                    })
                }
            }
            None => scan_pool_dist_segments(
                db,
                def,
                &batch,
                &global_filter,
                req,
                inline_dd,
                dd_cap,
                &fast,
                has_tombstones,
                &tombstoned,
                has_overlays,
                req_pf_flags,
                req_min_board,
                req_pos_mask,
                &cancel_flag,
                is_cancelled,
            ),
        }
    };

    let mut state = run_dist_pass(initial_track_facing)?;
    // Zero-loss fallback: if we speculatively skipped `facing_hists` (e.g. `VPIP`), and the subject
    // had ZERO sized aggressive actions across the entire query while facing at least one bet,
    // re-run with `track_facing = true` so `stat_uses_facing_histogram` gets exact facing buckets.
    if facing_mode == FacingHistMode::SpeculativeSkip
        && state.skipped_facing_any
        && state.hists.iter().all(|h| h.total_sized == 0)
    {
        state = run_dist_pass(true)?;
    }

    let total_opps = state.acc.opps;
    let mut stat = state.acc.into_result(def);
    stat.won_any_pot_cases = state.extended.won_hand_cases;
    stat.went_to_sd_cases = state.extended.went_to_sd_cases;
    stat.won_at_sd_cases = state.extended.won_at_sd_cases;
    let use_facing = stat_uses_facing_histogram(def, &state.hists, &state.facing_hists, total_opps);
    let dd_opt = inline_dd.map(|spec| {
        state.compact_dd_top();
        let dd_use_facing = spec.is_facing_bet.unwrap_or(use_facing);
        let all_sorted: Vec<DrilldownEntry> = std::mem::take(&mut state.dd_top)
            .into_iter()
            .map(|(mut e, own_bp, facing_bp)| {
                e.sizing_bp = if dd_use_facing { facing_bp } else { own_bp };
                e
            })
            .collect();
        let page: Vec<DrilldownEntry> = if spec.offset >= all_sorted.len() {
            Vec::new()
        } else if spec.limit == 0 {
            all_sorted.into_iter().skip(spec.offset).collect()
        } else {
            all_sorted.into_iter().skip(spec.offset).take(spec.limit).collect()
        };
        HandDrilldownResult {
            stat_id: def.id.clone(),
            set: spec.set,
            minus_stat_id: None,
            resolved_dependency_stats: vec![def.id.clone()],
            total_count: state.dd_matched_total,
            total_is_lower_bound: false,
            limit: spec.limit,
            offset: spec.offset,
            hands: page,
        }
    });

    let histograms = if use_facing {
        state
            .facing_hists
            .into_iter()
            .map(|h| h.finish(total_opps, true))
            .collect()
    } else {
        state
            .hists
            .into_iter()
            .map(|h| h.finish(total_opps, false))
            .collect()
    };

    Ok((
        CellDistribution {
            stat_scope: def.scope,
            stat,
            extended: state.extended,
            histograms,
            matrix: state.matrix,
            categories: state.categories,
            postflop_diagram: state.postflop_diagram,
        },
        dd_opt,
    ))
}

/// Convenience helper computing both a stat batch (`StatEngine::compute`) and a Cell Inspector
/// distribution (`compute_cell_distribution`) over the same subject & query filter.
pub fn compute_stats_and_distribution(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_ids: &[&str],
    dist_stat_id: &str,
    req: &CellDistributionRequest,
) -> Result<(HashMap<String, StatResult>, CellDistribution)> {
    compute_stats_and_distribution_cancellable(
        db,
        registry,
        subject,
        query,
        stat_ids,
        dist_stat_id,
        req,
        &|| false,
    )
}

/// Cooperatively cancellable variant of [`compute_stats_and_distribution`].
#[allow(clippy::too_many_arguments)]
pub fn compute_stats_and_distribution_cancellable<F>(
    db: &Database,
    registry: &StatRegistry,
    subject: &Subject,
    query: &QueryFilter,
    stat_ids: &[&str],
    dist_stat_id: &str,
    req: &CellDistributionRequest,
    is_cancelled: &F,
) -> Result<(HashMap<String, StatResult>, CellDistribution)>
where
    F: Fn() -> bool + Sync,
{
    let stats = StatEngine::compute_cancellable(db, registry, subject, query, stat_ids, is_cancelled)?;
    let dist = compute_cell_distribution_cancellable(
        db,
        registry,
        subject,
        query,
        dist_stat_id,
        req,
        is_cancelled,
    )?;
    Ok((stats, dist))
}

#[inline]
fn bump_action_counters(
    action: ActionKind,
    is_allin: bool,
    fold: &mut u64,
    check: &mut u64,
    call: &mut u64,
    bet_raise: &mut u64,
    allin: &mut u64,
) {
    match action {
        ActionKind::Fold => *fold += 1,
        ActionKind::Check => *check += 1,
        ActionKind::Call => {
            if is_allin {
                *allin += 1;
            } else {
                *call += 1;
            }
        }
        ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => {
            if is_allin {
                *allin += 1;
            } else {
                *bet_raise += 1;
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod ws3_tests {
    use super::{compute_cell_distribution_with_hands, CellDistributionRequest, InlineDrilldownSpec};
    use crate::{canonical_pack, AliasMember, HandSet, QueryFilter, StatEngine, Subject};
    use pd_model::{
        canonicalize_and_verify, ActionKind, BoardSet, Card, Currency, GameFormat, GameType,
        HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street, Units,
    };
    use pd_storage::Database;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn ws3_distributions_alias_multiseat_and_lazy_strength_parity() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pd_ws3_dist_parity_{}_{nanos}",
            std::process::id()
        ));
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb: Units = 10_000;
        let mut bs = BoardSet::EMPTY;
        bs.set_board(
            0,
            &["As", "Kd", "7c"]
                .iter()
                .map(|t| Card::parse(t).unwrap())
                .collect::<Vec<_>>(),
        );

        let mk = |idx: i64, cbet: bool| {
            let mut events = vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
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
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            ];
            if cbet {
                events.push(RawEvent::simple(1, Street::Flop, ActionKind::Bet, 2 * bb));
                events.push(RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0));
                events.push(RawEvent::simple(
                    1,
                    Street::Flop,
                    ActionKind::UncalledReturn,
                    2 * bb,
                ));
                events.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 6 * bb));
            } else {
                events.push(RawEvent::simple(1, Street::Flop, ActionKind::Check, 0));
                events.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 6 * bb));
            }
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: format!("ds_{idx}"),
                tournament_id: None,
                table_name: "T".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_760_200_000 + idx * 10,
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
                        hole_cards: HoleCards::parse_tokens("Ah Kh"),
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
                        hole_cards: HoleCards::parse_tokens("Qd Js"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ],
                events,
                boards: bs,
                raw_text: format!("Hand #{idx}"),
            };
            canonicalize_and_verify(raw, 1, idx as u32).unwrap()
        };

        for seg_i in 0..3i64 {
            let hs: Vec<_> = (0..10i64)
                .map(|j| mk(seg_i * 10 + j, j % 2 == 0))
                .collect();
            db.ingest_hands(&format!("ds_{seg_i}.txt"), hs, vec![])
                .unwrap();
        }

        let reg = canonical_pack();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let vill_id = db.resolve_player_id(Room::PokerStars, "Villain").unwrap().unwrap();
        let alias = Subject::alias(
            "Both",
            vec![
                AliasMember::unbounded(hero_id),
                AliasMember::unbounded(vill_id),
            ],
        );
        let qf = QueryFilter::default();
        let req = CellDistributionRequest::default();
        let dd_spec = InlineDrilldownSpec {
            set: HandSet::Opportunity,
            offset: 0,
            limit: 10,
            only_with_hole_cards: false,
            sizing_basis: super::SizingBasis::AmountToPot,
            is_facing_bet: None,
        };

        for stat_id in ["VPIP", "CBET_FLOP"] {
            let (pool_dist, pool_dd) = compute_cell_distribution_with_hands(
                &db,
                &reg,
                &Subject::AllPlayers,
                &qf,
                stat_id,
                &req,
                Some(&dd_spec),
            )
            .unwrap();
            let (alias_dist, alias_dd) = compute_cell_distribution_with_hands(
                &db,
                &reg,
                &alias,
                &qf,
                stat_id,
                &req,
                Some(&dd_spec),
            )
            .unwrap();
            let vm_pool =
                StatEngine::compute(&db, &reg, &Subject::AllPlayers, &qf, &[stat_id]).unwrap();
            assert_eq!(pool_dist.stat.opps, vm_pool[stat_id].opps, "{stat_id}");
            assert_eq!(pool_dist.stat.actions, vm_pool[stat_id].actions, "{stat_id}");
            assert_eq!(alias_dist.stat.opps, pool_dist.stat.opps, "{stat_id}");
            assert_eq!(alias_dist.stat.actions, pool_dist.stat.actions, "{stat_id}");
            assert_eq!(alias_dist.extended, pool_dist.extended, "{stat_id}");
            assert_eq!(alias_dist.categories.classified_count, pool_dist.categories.classified_count);
            assert_eq!(
                alias_dist.postflop_diagram.classified_count,
                pool_dist.postflop_diagram.classified_count
            );
            assert_eq!(
                alias_dd.as_ref().unwrap().hands,
                pool_dd.as_ref().unwrap().hands,
                "{stat_id} inline dd"
            );
        }

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w25_cell_dist_sidecar_and_cold_fast_paths_match_full_replay_exact() {
        use crate::decisions_sidecar::ensure_decisions_sidecars;
        use crate::query::QueryFilter;
        use crate::{canonical_pack, compute_cell_distribution_with_hands, HandSet, Subject};
        use pd_model::{
            canonicalize_and_verify, ActionKind, BoardSet, Card, Currency, GameFormat, GameType,
            HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street,
        };
        use pd_storage::Database;

        let dir = std::env::temp_dir().join(format!(
            "pd_dist_w25_parity_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        let bb = 10_000i64;
        // Build 3-handed scenarios covering:
        // - mode 0: Hero opens BTN, BB calls, Hero c-bets flop, BB folds
        // - mode 1: Hero opens BTN, BB calls, Hero checks flop (CBET_FLOP miss), goes to turn/river
        // - mode 2: Hero folds preflop (CO/BTN), Villain raises, BB calls (tests !VPIP fast path!)
        // - mode 3: PassiveOnly player NEVER raises preflop (only folds/calls -> tests facing_hists fallback!)
        let mk = |idx: i64, mode: i64| {
            let mut bs = BoardSet::default();
            let mut events = vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            ];
            if mode == 0 || mode == 1 {
                bs.num_boards = 1;
                bs.lens[0] = if mode == 0 { 3 } else { 5 };
                bs.boards[0][0] = Card::parse("As").unwrap();
                bs.boards[0][1] = Card::parse("7d").unwrap();
                bs.boards[0][2] = Card::parse("2c").unwrap();
                if mode == 1 {
                    bs.boards[0][3] = Card::parse("9h").unwrap();
                    bs.boards[0][4] = Card::parse("4s").unwrap();
                }
                events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 3 * bb));
                events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0));
                events.push(RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb));
                if mode == 0 {
                    events.push(RawEvent::simple(3, Street::Flop, ActionKind::Check, 0));
                    events.push(RawEvent::simple(1, Street::Flop, ActionKind::Bet, 3 * bb));
                    events.push(RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0));
                    events.push(RawEvent::simple(
                        1,
                        Street::Flop,
                        ActionKind::UncalledReturn,
                        3 * bb,
                    ));
                    events.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 65_000));
                } else {
                    events.push(RawEvent::simple(3, Street::Flop, ActionKind::Check, 0));
                    events.push(RawEvent::simple(1, Street::Flop, ActionKind::Check, 0));
                    events.push(RawEvent::simple(3, Street::Turn, ActionKind::Check, 0));
                    events.push(RawEvent::simple(1, Street::Turn, ActionKind::Check, 0));
                    events.push(RawEvent::simple(3, Street::River, ActionKind::Check, 0));
                    events.push(RawEvent::simple(1, Street::River, ActionKind::Check, 0));
                    events.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 65_000));
                }
            } else {
                // Hero folds preflop on BTN; SB (Villain) raises to 3bb (+25k), BB (PassiveOnly) folds or calls (+20k).
                events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0));
                events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Raise, 25_000));
                if mode == 2 {
                    events.push(RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0));
                    events.push(RawEvent::simple(
                        2,
                        Street::Preflop,
                        ActionKind::UncalledReturn,
                        20_000,
                    ));
                    events.push(RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 20_000));
                } else {
                    bs.num_boards = 1;
                    bs.lens[0] = 3;
                    bs.boards[0][0] = Card::parse("Kc").unwrap();
                    bs.boards[0][1] = Card::parse("8s").unwrap();
                    bs.boards[0][2] = Card::parse("3d").unwrap();
                    events.push(RawEvent::simple(3, Street::Preflop, ActionKind::Call, 20_000));
                    events.push(RawEvent::simple(2, Street::Flop, ActionKind::Bet, 3 * bb));
                    events.push(RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0));
                    events.push(RawEvent::simple(
                        2,
                        Street::Flop,
                        ActionKind::UncalledReturn,
                        3 * bb,
                    ));
                    events.push(RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 60_000));
                }
            }
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: format!("w25_{idx}"),
                tournament_id: None,
                table_name: "T".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_760_300_000 + idx * 10,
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
                        hole_cards: HoleCards::parse_tokens("Ah Kh"),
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
                        hole_cards: HoleCards::parse_tokens("Qd Js"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 3,
                        player_name: "PassiveOnly".into(),
                        starting_stack: 100 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Tc 9c"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                ],
                events,
                boards: bs,
                raw_text: format!("Hand #{idx}"),
            };
            canonicalize_and_verify(raw, 1, idx as u32).unwrap()
        };

        for seg_i in 0..3i64 {
            let hs: Vec<_> = (0..12i64)
                .map(|j| mk(seg_i * 12 + j, j % 4))
                .collect();
            db.ingest_hands(&format!("w25_{seg_i}.txt"), hs, vec![])
                .unwrap();
        }

        let reg = canonical_pack();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let passive_id = db
            .resolve_player_id(Room::PokerStars, "PassiveOnly")
            .unwrap()
            .unwrap();
        let qf = QueryFilter::default();
        let req = CellDistributionRequest::default();

        let cases = [
            (Subject::SinglePlayer(hero_id), "VPIP", HandSet::Action),
            (Subject::SinglePlayer(hero_id), "PFR", HandSet::Action),
            (Subject::SinglePlayer(hero_id), "CBET_FLOP", HandSet::Action),
            (Subject::SinglePlayer(hero_id), "CBET_FLOP", HandSet::Opportunity),
            (Subject::SinglePlayer(passive_id), "VPIP", HandSet::Action),
            (Subject::SinglePlayer(passive_id), "FOLD_TO_CBET_FLOP", HandSet::Action),
            (Subject::AllPlayers, "VPIP", HandSet::Action),
            (Subject::AllPlayers, "CBET_FLOP", HandSet::Action),
            (Subject::AllPlayers, "CBET_FLOP", HandSet::Miss),
        ];

        // 1. Cold pass (no `decisions_hot.bin` / `decisions_ev.bin`)
        let cold_results: Vec<_> = cases
            .iter()
            .map(|(subj, stat_id, set)| {
                let dd = InlineDrilldownSpec {
                    set: *set,
                    offset: 0,
                    limit: 50,
                    only_with_hole_cards: false,
                    sizing_basis: super::SizingBasis::AmountToPot,
                    is_facing_bet: None,
                };
                compute_cell_distribution_with_hands(&db, &reg, subj, &qf, stat_id, &req, Some(&dd))
                    .unwrap()
            })
            .collect();

        // Verify PassiveOnly VPIP speculative fallback populated facing histograms!
        let passive_vpip = &cold_results[4].0;
        assert!(
            passive_vpip
                .histograms
                .iter()
                .any(|h| h.is_facing_bet && h.total_opps > 0),
            "0-raise player VPIP must fall back to facing_hists with zero loss"
        );

        // 2. Build Lean sidecars (`decisions_hot.bin` + `decisions_ev.bin` + `decisions_lines.bin`, NO `decisions_num.bin`)
        ensure_decisions_sidecars(&db).unwrap();

        let assert_dist_parity = |label: &str,
                                  req_check: &CellDistributionRequest,
                                  refs: &[(super::CellDistribution, Option<crate::HandDrilldownResult>)]| {
            for ((subj, stat_id, set), (cold_dist, cold_dd)) in cases.iter().zip(refs.iter()) {
                let dd = InlineDrilldownSpec {
                    set: *set,
                    offset: 0,
                    limit: 50,
                    only_with_hole_cards: false,
                    sizing_basis: super::SizingBasis::AmountToPot,
                    is_facing_bet: None,
                };
                let (got_dist, got_dd) = compute_cell_distribution_with_hands(
                    &db,
                    &reg,
                    subj,
                    &qf,
                    stat_id,
                    req_check,
                    Some(&dd),
                )
                .unwrap();
                assert_eq!(got_dist.stat.opps, cold_dist.stat.opps, "{label} {stat_id} {subj:?} opps");
                assert_eq!(
                    got_dist.stat.actions, cold_dist.stat.actions,
                    "{label} {stat_id} {subj:?} actions"
                );
                assert!(
                    (got_dist.stat.ev_from_node_bb_total - cold_dist.stat.ev_from_node_bb_total)
                        .abs()
                        < 1e-9,
                    "{label} {stat_id} {subj:?} ev_from_node_bb_total"
                );
                assert!(
                    (got_dist.stat.net_from_node_bb_total - cold_dist.stat.net_from_node_bb_total)
                        .abs()
                        < 1e-9,
                    "{label} {stat_id} {subj:?} net_from_node_bb_total"
                );
                for st_k in 0..4 {
                    assert!(
                        (got_dist.stat.ev_from_street_bb_total[st_k]
                            - cold_dist.stat.ev_from_street_bb_total[st_k])
                            .abs()
                            < 1e-9,
                        "{label} {stat_id} {subj:?} ev_from_street_bb_total[{st_k}]"
                    );
                }
                assert_eq!(got_dist.extended, cold_dist.extended, "{label} {stat_id} {subj:?} extended");
                assert_eq!(
                    got_dist.histograms.len(),
                    cold_dist.histograms.len(),
                    "{label} {stat_id} {subj:?} hists len"
                );
                for (lh, ch) in got_dist.histograms.iter().zip(&cold_dist.histograms) {
                    assert_eq!(lh.basis, ch.basis, "{label} {stat_id} {subj:?}");
                    assert_eq!(lh.is_facing_bet, ch.is_facing_bet, "{label} {stat_id} {subj:?}");
                    assert_eq!(
                        lh.total_sized_actions, ch.total_sized_actions,
                        "{label} {stat_id} {subj:?} {:?}",
                        lh.basis
                    );
                    assert_eq!(lh.total_opps, ch.total_opps, "{label} {stat_id} {subj:?}");
                    assert_eq!(lh.allin_count, ch.allin_count, "{label} {stat_id} {subj:?}");
                    assert_eq!(lh.min_size_bp, ch.min_size_bp, "{label} {stat_id} {subj:?}");
                    assert_eq!(lh.max_size_bp, ch.max_size_bp, "{label} {stat_id} {subj:?}");
                    for (lb, cb) in lh.buckets.iter().zip(&ch.buckets) {
                        assert_eq!(lb.count, cb.count);
                        assert_eq!(lb.opps, cb.opps);
                        assert_eq!(lb.min_size_bp, cb.min_size_bp);
                        assert_eq!(lb.max_size_bp, cb.max_size_bp);
                        assert_eq!(lb.next_villain_fcr, cb.next_villain_fcr);
                        assert_eq!(lb.next_hero_fcr, cb.next_hero_fcr);
                        assert_eq!(lb.next_hero_bx, cb.next_hero_bx);
                    }
                }
                assert_eq!(got_dist.matrix.known_hands, cold_dist.matrix.known_hands);
                assert_eq!(got_dist.matrix.unknown_hands, cold_dist.matrix.unknown_hands);
                for (lc, cc) in got_dist.matrix.cells.iter().zip(cold_dist.matrix.cells.iter()) {
                    assert_eq!(lc.opps, cc.opps);
                    assert_eq!(lc.actions, cc.actions);
                    assert_eq!(lc.fold, cc.fold);
                    assert_eq!(lc.check, cc.check);
                    assert_eq!(lc.call, cc.call);
                    assert_eq!(lc.bet_raise, cc.bet_raise);
                    assert_eq!(lc.allin, cc.allin);
                    assert!((lc.ev_bb_sum - cc.ev_bb_sum).abs() < 1e-9);
                    assert!((lc.net_bb_sum - cc.net_bb_sum).abs() < 1e-9);
                }
                assert_eq!(
                    got_dist.categories.classified_count,
                    cold_dist.categories.classified_count
                );
                assert_eq!(
                    got_dist.categories.unclassified_count,
                    cold_dist.categories.unclassified_count
                );
                for (lc, cc) in got_dist
                    .categories
                    .categories
                    .iter()
                    .zip(&cold_dist.categories.categories)
                {
                    assert_eq!(lc.count, cc.count);
                    assert_eq!(lc.actions, cc.actions);
                    assert_eq!(lc.fold, cc.fold);
                    assert_eq!(lc.check, cc.check);
                    assert_eq!(lc.call, cc.call);
                    assert_eq!(lc.bet_raise, cc.bet_raise);
                    assert_eq!(lc.allin, cc.allin);
                }
                assert_eq!(
                    got_dist.postflop_diagram.classified_count,
                    cold_dist.postflop_diagram.classified_count
                );
                assert_eq!(
                    got_dd.as_ref().unwrap().total_count,
                    cold_dd.as_ref().unwrap().total_count,
                    "{label} {stat_id} {subj:?} dd total"
                );
                assert_eq!(
                    got_dd.as_ref().unwrap().hands,
                    cold_dd.as_ref().unwrap().hands,
                    "{label} {stat_id} {subj:?} dd hands"
                );
            }
        };

        // 3a. Lean sidecar pass (5-basis default req + 4-basis non-InBB zero-event CBET path)
        assert_dist_parity("lean-5basis", &req, &cold_results);
        let req_4basis = CellDistributionRequest {
            histograms: req
                .histograms
                .iter()
                .filter(|h| h.basis != super::SizingBasis::InBB)
                .cloned()
                .collect(),
            ..req.clone()
        };
        let (lean_4b_dist, lean_4b_dd) = compute_cell_distribution_with_hands(
            &db,
            &reg,
            &Subject::AllPlayers,
            &qf,
            "CBET_FLOP",
            &req_4basis,
            Some(&InlineDrilldownSpec {
                set: HandSet::Action,
                offset: 0,
                limit: 50,
                only_with_hole_cards: false,
                sizing_basis: super::SizingBasis::AmountToPot,
                is_facing_bet: None,
            }),
        )
        .unwrap();
        let (cold_cbet_dist, cold_cbet_dd) = &cold_results[7];
        assert_eq!(lean_4b_dist.stat.actions, cold_cbet_dist.stat.actions);
        assert_eq!(lean_4b_dist.extended, cold_cbet_dist.extended);
        assert_eq!(lean_4b_dist.histograms.len(), 4);
        for (lh, ch) in lean_4b_dist.histograms.iter().zip(&cold_cbet_dist.histograms[..4]) {
            assert_eq!(lh.basis, ch.basis);
            assert_eq!(lh.total_sized_actions, ch.total_sized_actions);
            assert_eq!(lh.min_size_bp, ch.min_size_bp);
            assert_eq!(lh.max_size_bp, ch.max_size_bp);
            for (lb, cb) in lh.buckets.iter().zip(&ch.buckets) {
                assert_eq!(lb.count, cb.count);
                assert_eq!(lb.next_villain_fcr, cb.next_villain_fcr);
                assert_eq!(lb.next_hero_fcr, cb.next_hero_fcr);
                assert_eq!(lb.next_hero_bx, cb.next_hero_bx);
            }
        }
        assert_eq!(
            lean_4b_dd.as_ref().unwrap().hands,
            cold_cbet_dd.as_ref().unwrap().hands
        );

        // 3b. Full numeric sidecar pass (`decisions_num.bin` v2: zero-`events.zst` across ALL 5 bases + `facing_hists`!)
        crate::decisions_sidecar::ensure_decisions_sidecars_cancellable(&db, true, &|| false)
            .unwrap();
        assert_dist_parity("full-num-5basis", &req, &cold_results);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
