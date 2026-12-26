use crate::drilldown::{DrilldownEntry, HandDrilldownResult, HandSet};
use crate::error::{Result, StatsError};
use crate::query::{canonical_hero_position, canonical_table_position, QueryFilter, Subject};
use crate::vm::{
    collect_seg_groups_from_slice, db_has_live_overlays, load_tombstoned_set, poll_cancel,
    stats_pool, vm_segment_corrupt_err, CompiledBatch, DecisionCtx, EvalView,
    EventSuperchunkCursor, HandScratch, MemberRoomChecker, MultiSeatScratch, PlainStatDef,
    ReplayOpts, StatAccumulator, StatDef, StatEngine, StatRegistry, StatResult, StatScope,
    StatValueMode, redact_stat_result_for_pending_ev, DTAG_HERO_PFR, DTAG_HERO_VPIP,
    DTAG_IS_PFA, POOL_EVENT_SUPERCHUNK_BLOCKS, POOL_NORMAL_SEG_MAX_PH, ZERO_PLAYER_HAND_REC,
};
use pd_equity::classify::{
    classify_hand, unpack_draws, unpack_hand_class, unpack_postflop_category, HandClass,
    PostflopCategory,
};
use pd_model::{
    pf_flags, ActionKind, Card, EventV2Rec, GameType, HandRec, PlayerHandRec, Position, Room,
    Street, Units, UNIT_SCALE,
};
use pd_storage::segment::{EventCursor, PlayerEventCache};
use pd_storage::{Database, SegmentReader};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ev_pending: bool,
}

fn redact_distribution_and_dd_for_pending_ev(
    dist: &mut CellDistribution,
    dd_opt: &mut Option<HandDrilldownResult>,
    stat_depends_on_ev: bool,
    membership_depends_on_ev: bool,
) {
    dist.ev_pending = true;
    redact_stat_result_for_pending_ev(
        &mut dist.stat,
        stat_depends_on_ev,
        membership_depends_on_ev,
    );
    dist.extended.weak_ev_bb_sum = 0.0;
    for hist in &mut dist.histograms {
        for bucket in &mut hist.buckets {
            bucket.ev_from_node_bb_sum = 0.0;
        }
    }
    for cell in dist.matrix.cells.iter_mut() {
        cell.ev_bb_sum = 0.0;
        cell.action_ev_bb_sum = 0.0;
    }
    for cat in dist.categories.categories.iter_mut() {
        cat.ev_bb_sum = 0.0;
        cat.action_ev_bb_sum = 0.0;
    }
    for cls in &mut dist.postflop_diagram.classes {
        cls.ev_from_node_bb_sum = 0.0;
    }
    if let Some(dd) = dd_opt.as_mut() {
        dd.ev_pending = true;
        for hand in &mut dd.hands {
            hand.ev_net_bb = 0.0;
            hand.ev_from_node_bb = 0.0;
        }
    }
}

impl CellDistribution {
    pub fn histogram(&self, basis: SizingBasis) -> Option<&SizingHistogram> {
        self.histograms.iter().find(|h| h.basis == basis)
    }
}

struct HistAcc {
    basis: SizingBasis,
    defs: Vec<SizingBucketDef>,
    counts: Vec<u64>,
    opps_counts: Vec<u64>,
    ev_sums: Vec<f64>,
    net_sums: Vec<f64>,
    bp_sums: Vec<i128>,
    min_bps: Vec<Option<i64>>,
    max_bps: Vec<Option<i64>>,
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
    global_min_bp: Option<i64>,
    global_max_bp: Option<i64>,
}

impl HistAcc {
    fn new(spec: &HistogramSpec) -> Self {
        let defs = spec
            .buckets
            .clone()
            .unwrap_or_else(|| default_buckets_for_basis(spec.basis));
        let n = defs.len();
        Self {
            basis: spec.basis,
            defs,
            counts: vec![0; n],
            opps_counts: vec![0; n],
            ev_sums: vec![0.0; n],
            net_sums: vec![0.0; n],
            bp_sums: vec![0; n],
            min_bps: vec![None; n],
            max_bps: vec![None; n],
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
            global_min_bp: None,
            global_max_bp: None,
        }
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
        if is_facing_allin {
            self.allin_count += 1;
        }
        self.total_bp_sum += bp as i128;
        self.global_min_bp = Some(self.global_min_bp.map_or(bp, |m| m.min(bp)));
        self.global_max_bp = Some(self.global_max_bp.map_or(bp, |m| m.max(bp)));

        if let Some(idx) = find_bucket_index(&self.defs, bp) {
            self.opps_counts[idx] += 1;
            self.bp_sums[idx] += bp as i128;
            self.min_bps[idx] = Some(self.min_bps[idx].map_or(bp, |m| m.min(bp)));
            self.max_bps[idx] = Some(self.max_bps[idx].map_or(bp, |m| m.max(bp)));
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
        if is_allin {
            self.allin_count += 1;
        }
        self.total_bp_sum += bp as i128;
        self.global_min_bp = Some(self.global_min_bp.map_or(bp, |m| m.min(bp)));
        self.global_max_bp = Some(self.global_max_bp.map_or(bp, |m| m.max(bp)));

        if let Some(idx) = find_bucket_index(&self.defs, bp) {
            self.counts[idx] += 1;
            self.ev_sums[idx] += ev_node_bb;
            self.net_sums[idx] += net_bb;
            self.bp_sums[idx] += bp as i128;
            self.min_bps[idx] = Some(self.min_bps[idx].map_or(bp, |m| m.min(bp)));
            self.max_bps[idx] = Some(self.max_bps[idx].map_or(bp, |m| m.max(bp)));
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
        if let Some(m) = other.global_min_bp {
            self.global_min_bp = Some(self.global_min_bp.map_or(m, |cur| cur.min(m)));
        }
        if let Some(m) = other.global_max_bp {
            self.global_max_bp = Some(self.global_max_bp.map_or(m, |cur| cur.max(m)));
        }
        for idx in 0..self.counts.len() {
            self.counts[idx] += other.counts[idx];
            self.opps_counts[idx] += other.opps_counts[idx];
            self.ev_sums[idx] += other.ev_sums[idx];
            self.net_sums[idx] += other.net_sums[idx];
            self.bp_sums[idx] += other.bp_sums[idx];
            if let Some(m) = other.min_bps[idx] {
                self.min_bps[idx] = Some(self.min_bps[idx].map_or(m, |cur| cur.min(m)));
            }
            if let Some(m) = other.max_bps[idx] {
                self.max_bps[idx] = Some(self.max_bps[idx].map_or(m, |cur| cur.max(m)));
            }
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
                    min_size_bp: self.min_bps[idx],
                    max_size_bp: self.max_bps[idx],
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
            min_size_bp: self.global_min_bp,
            max_size_bp: self.global_max_bp,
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
            let ev_pending = db.has_ev_overlay_backfill_pending();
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
                ev_pending,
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
                    ev_pending,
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

struct DistState {
    acc: StatAccumulator,
    extended: ExtendedStatSummary,
    hists: Vec<HistAcc>,
    facing_hists: Vec<HistAcc>,
    matrix: Matrix13x13,
    categories: PostflopCategoryBreakdown,
    postflop_diagram: PostflopDiagram19,
    dd_matched_total: u64,
    dd_top: Vec<(DrilldownEntry, Option<i64>, Option<i64>)>,
    dd_cap: usize,
    dd_worst_ts_uid: Option<(i64, u64)>,
}

impl DistState {
    fn new(req: &CellDistributionRequest, dd_cap: usize) -> Self {
        Self {
            acc: StatAccumulator::default(),
            extended: ExtendedStatSummary::default(),
            hists: req.histograms.iter().map(HistAcc::new).collect(),
            facing_hists: req.histograms.iter().map(HistAcc::new).collect(),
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
    replay_opts: ReplayOpts,
    seat_bounties: Option<&[pd_model::Units; 16]>,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    scratch: &mut HandScratch,
    state: &mut DistState,
) {
    if !dist_hand_precheck(hand, player, def, batch, global_filter) {
        return;
    }
    scratch.replay_with_opts_and_bounties(hand, player, events, replay_opts, seat_bounties);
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
fn eval_dist_seats_multi_or_single(
    seg_id: u32,
    hand: &HandRec,
    targets: &[PlayerHandRec],
    events: &[EventV2Rec],
    def: &PlainStatDef,
    batch: &CompiledBatch,
    global_filter: &crate::query::CompiledFilter,
    replay_opts: ReplayOpts,
    seat_bounties: Option<&[pd_model::Units; 16]>,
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
    if eligible_buf.is_empty() {
        return;
    }
    if eligible_buf.len() >= 2
        && multi.replay_hand_multi_seat_with_bounties(
            hand,
            eligible_buf,
            events,
            replay_opts,
            seat_bounties,
        )
    {
        for p in eligible_buf.iter() {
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
        for p in eligible_buf.iter() {
            multi
                .scratch
                .replay_with_opts_and_bounties(hand, p, events, replay_opts, seat_bounties);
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
        let max_k = batch.stats[0].slot_max_ev_street.min(3) as usize;
        for k in 0..=max_k {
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
        let mean_val = if let StatValueMode::Mean { field, .. } = def.value_mode {
            let v = view.read_field(field);
            if !v.is_finite() {
                return;
            }
            Some(v)
        } else {
            None
        };
        state.acc.opps += 1;
        let matched = match mean_val {
            Some(v) => {
                state.acc.value_sum += v;
                true
            }
            None => compiled_stat.act.eval(&view),
        };
        if matched {
            record_match(state, ev_net_bb, net_bb);
        }

        let rep_dec = select_hand_scope_decision_idx(def, scratch)
            .and_then(|i| scratch.decisions.get(i));
        if let Some(d) = rep_dec {
            let ev_node_bb = d.ev_from_node_units as f64 / bb;
            let is_ai = d.is_mode_allin(global_filter.allin_mode);
            let strength_slot = resolve_postflop_strength_slot(hand, player, d.street);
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
            let should_size = if req.histogram_actions_only {
                matched && matches!(d.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
            } else {
                matches!(d.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
            };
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
            if d.to_call > 0 && d.facing_aggr_bet_eff > 0 {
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
                StatValueMode::Mean { field, .. } => {
                    if !view.read_field(field).is_finite() {
                        continue;
                    }
                    true
                }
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
    for (d_idx, dec) in scratch.decisions.iter().enumerate() {
        let matched = if let Some((target_idx, target_matched)) = chosen_single {
            if d_idx != target_idx {
                continue;
            }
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
            let mean_val = if let StatValueMode::Mean { field, .. } = def.value_mode {
                let v = view.read_field(field);
                if !v.is_finite() {
                    continue;
                }
                Some(v)
            } else {
                None
            };
            state.acc.opps += 1;
            match mean_val {
                Some(v) => {
                    state.acc.value_sum += v;
                    true
                }
                None => compiled_stat.act.eval(&view),
            }
        };

        let ev_node_bb = dec.ev_from_node_units as f64 / bb;
        let net_node_bb = dec.net_from_node_units as f64 / bb;
        let is_ai = dec.is_mode_allin(global_filter.allin_mode);
        let strength_slot = resolve_postflop_strength_slot(hand, player, dec.street);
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

        let should_size = if req.histogram_actions_only {
            matched && matches!(dec.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
        } else {
            matches!(dec.action, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
        };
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
        if dec.to_call > 0 && dec.facing_aggr_bet_eff > 0 {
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

        let dec_cat = resolve_postflop_category(hand, player, dec.street);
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
    stage_base: Option<&crate::stage_filter::StageBaseStacks>,
    mystery_starts: Option<&std::collections::HashMap<(u8, u64), (i64, u64)>>,
    req: &CellDistributionRequest,
    inline_dd: Option<&InlineDrilldownSpec>,
    dd_cap: usize,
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
        if stage_base.is_some() && !seg.has_tournament_hashes() {
            continue;
        }
        live_segs.push(seg);
    }
    if live_segs.is_empty() {
        return Ok(DistState::new(req, dd_cap));
    }

    let replay_opts = batch.replay_opts_for_filter(global_filter);
    let is_selective = (req_pf_flags != 0
        || req_min_board != 0
        || (req_pos_mask != 0 && req_pos_mask.count_ones() <= 2))
        && live_segs.len() >= 2;

    if is_selective {
        return stats_pool().install(|| {
            live_segs
                .par_iter()
                .try_fold(
                    || {
                        (
                            DistState::new(req, dd_cap),
                            MultiSeatScratch::new(),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<PlayerHandRec>::with_capacity(16),
                        )
                    },
                    |(
                        mut local_st,
                        mut multi,
                        mut blk_buf,
                        mut raw_chunk,
                        mut matched_recs,
                        mut eligible_buf,
                    ),
                     &seg|
                     -> Result<_> {
                        if poll_cancel(cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let seg_id = seg.header().segment_id;
                        let hands = seg.hands();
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
                                    if (idx_b & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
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
                                    if !crate::stage_filter::passes_mystery_phase_filter(
                                        mystery_starts,
                                        seg,
                                        hand,
                                        raw_rec.hand_local_idx,
                                        global_filter,
                                    ) {
                                        continue;
                                    }
                                    if has_overlays {
                                        if !global_filter.matches_hand_pre_overlay(hand, &raw_rec) {
                                            continue;
                                        }
                                    } else if !global_filter.matches_hand(hand, &raw_rec) {
                                        continue;
                                    }
                                    let mut rec = raw_rec;
                                    let mut hand_buf;
                                    let eff_hand = if has_overlays {
                                        hand_buf = *hand;
                                        overlays.apply_hand(&mut hand_buf, &mut rec);
                                        if !global_filter.matches_hand(&hand_buf, &rec) {
                                            continue;
                                        }
                                        &hand_buf
                                    } else {
                                        hand
                                    };
                                    if !dist_hand_precheck(eff_hand, &rec, def, batch, global_filter) {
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
                                eligible_buf,
                            ));
                        }
                        let seg_bounties = if batch.needs_opp_bounty {
                            crate::stage_filter::build_pool_seg_bounties(
                                seg,
                                has_tombstones,
                                tombstoned,
                                cancel_flag,
                                is_cancelled,
                            )?
                        } else {
                            None
                        };
                        matched_recs.sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
                        let last_b_idx =
                            seg.event_block_for_hand_idx(matched_recs.last().unwrap().hand_local_idx);
                        let mut ev_cursor = EventSuperchunkCursor::new(seg);
                        let mut i = 0usize;
                        let mut groups = 0usize;
                        let mut stage_targets: Vec<PlayerHandRec> = Vec::new();
                        while i < matched_recs.len() {
                            if (groups & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                                return Err(StatsError::Cancelled);
                            }
                            groups += 1;
                            let h_local = matched_recs[i].hand_local_idx;
                            let mut j = i + 1;
                            while j < matched_recs.len() && matched_recs[j].hand_local_idx == h_local {
                                j += 1;
                            }
                            let raw_hand = &hands[h_local as usize];
                            let mut hand_buf;
                            let hand = if has_overlays {
                                hand_buf = *raw_hand;
                                overlays.apply_ev_to_hand_flags(&mut hand_buf);
                                &hand_buf
                            } else {
                                raw_hand
                            };
                            let ev_slice = ev_cursor.read_for_hand(
                                hand,
                                h_local,
                                matched_recs.len() - i,
                                last_b_idx,
                                || poll_cancel(cancel_flag, is_cancelled),
                            )?;
                            let hand_bounties = crate::stage_filter::seg_hand_bounties(
                                batch.needs_opp_bounty,
                                hand,
                                seg_bounties.as_deref(),
                                h_local,
                            );
                            if stage_base.is_some() {
                                let (t_sum, t_cnt, t_mask) =
                                    crate::stage_filter::compute_hand_table_stack_sum_mask(ev_slice);
                                stage_targets.clear();
                                for rec in &matched_recs[i..j] {
                                    let avg_st = crate::stage_filter::finish_avg_table_stack_units(
                                        rec, t_sum, t_cnt, t_mask,
                                    );
                                    if crate::stage_filter::passes_stage_x_filter(
                                        stage_base,
                                        seg,
                                        hand,
                                        rec,
                                        avg_st,
                                        global_filter,
                                    ) {
                                        stage_targets.push(*rec);
                                    }
                                }
                                if !stage_targets.is_empty() {
                                    eval_dist_seats_multi_or_single(
                                        seg_id,
                                        hand,
                                        &stage_targets,
                                        ev_slice,
                                        def,
                                        batch,
                                        global_filter,
                                        replay_opts,
                                        hand_bounties,
                                        req,
                                        inline_dd,
                                        &mut multi,
                                        &mut local_st,
                                        &mut eligible_buf,
                                    );
                                }
                            } else {
                                eval_dist_seats_multi_or_single(
                                    seg_id,
                                    hand,
                                    &matched_recs[i..j],
                                    ev_slice,
                                    def,
                                    batch,
                                    global_filter,
                                    replay_opts,
                                    hand_bounties,
                                    req,
                                    inline_dd,
                                    &mut multi,
                                    &mut local_st,
                                    &mut eligible_buf,
                                );
                            }
                            i = j;
                        }
                        Ok((
                            local_st,
                            multi,
                            blk_buf,
                            raw_chunk,
                            matched_recs,
                            eligible_buf,
                        ))
                    },
                )
                .map(|res| res.map(|(s, _, _, _, _, _)| s))
                .try_reduce(
                    || DistState::new(req, dd_cap),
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
        if seg.checked_hand_players_index()?.is_some()
            && seg.header().n_player_hands <= POOL_NORMAL_SEG_MAX_PH
        {
            normal_segs.push(seg);
        } else {
            fallback_segs.push(seg);
        }
    }
    if normal_segs.len() == 1 {
        fallback_segs.push(normal_segs.pop().unwrap());
    }

    let mut st = DistState::new(req, dd_cap);

    if !normal_segs.is_empty() {
        let part_st = stats_pool().install(|| {
            normal_segs
                .par_iter()
                .try_fold(
                    || {
                        (
                            DistState::new(req, dd_cap),
                            MultiSeatScratch::new(),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<PlayerHandRec>::with_capacity(16),
                            Vec::<u8>::new(),
                            Vec::<EventV2Rec>::new(),
                        )
                    },
                    |(
                        mut local_st,
                        mut multi,
                        mut blk_buf,
                        mut raw_chunk,
                        mut hand_order_players,
                        mut hand_counts,
                        mut overflow_recs,
                        mut eligible_buf,
                        mut ev_raw_buf,
                        mut ev_buf,
                    ),
                     &seg|
                     -> Result<_> {
                        if poll_cancel(cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        let seg_id = seg.header().segment_id;
                        let hands = seg.hands();
                        let n_blocks = seg.event_block_count();
                        let Some((hp_offsets, _)) = seg.checked_hand_players_index()? else {
                            return Ok((
                                local_st,
                                multi,
                                blk_buf,
                                raw_chunk,
                                hand_order_players,
                                hand_counts,
                                overflow_recs,
                                eligible_buf,
                                ev_raw_buf,
                                ev_buf,
                            ));
                        };
                        let n_hands = hands.len();
                        if n_blocks == 0 || n_hands == 0 || hp_offsets.len() <= n_hands {
                            return Ok((
                                local_st,
                                multi,
                                blk_buf,
                                raw_chunk,
                                hand_order_players,
                                hand_counts,
                                overflow_recs,
                                eligible_buf,
                                ev_raw_buf,
                                ev_buf,
                            ));
                        }
                        let total_slots = hp_offsets[n_hands] as usize;
                        hand_order_players.resize(total_slots, ZERO_PLAYER_HAND_REC);
                        hand_counts.clear();
                        hand_counts.resize(n_hands, 0);
                        overflow_recs.clear();
                        let need_bounties =
                            batch.needs_opp_bounty && crate::stage_filter::seg_may_have_bounties(seg);
                        let mut seg_bounties: Vec<[pd_model::Units; 16]> = if need_bounties {
                            vec![[0i64; 16]; n_hands]
                        } else {
                            Vec::new()
                        };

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
                                    if (idx_b & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                                        cancelled = true;
                                        return;
                                    }
                                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                        continue;
                                    }
                                    let h_local = raw_rec.hand_local_idx as usize;
                                    let Some(hand) = hands.get(h_local) else {
                                        continue;
                                    };
                                    if need_bounties
                                        && raw_rec.seat_idx < 16
                                        && raw_rec.bounty_units > 0
                                        && hand.has_bounty()
                                        && h_local < seg_bounties.len()
                                    {
                                        seg_bounties[h_local][raw_rec.seat_idx as usize] =
                                            raw_rec.bounty_units;
                                    }
                                    if (raw_rec.preflop_flags & req_pf_flags) != req_pf_flags {
                                        continue;
                                    }
                                    if hand.board_lens[0] < req_min_board {
                                        continue;
                                    }
                                    if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                        continue;
                                    }
                                    if !crate::stage_filter::passes_mystery_phase_filter(
                                        mystery_starts,
                                        seg,
                                        hand,
                                        raw_rec.hand_local_idx,
                                        global_filter,
                                    ) {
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
                                        if !global_filter.matches_hand_pre_overlay(hand, &raw_rec) {
                                            continue;
                                        }
                                    } else if !global_filter.matches_hand(hand, &raw_rec) {
                                        continue;
                                    }
                                    let mut rec = raw_rec;
                                    let mut hand_buf;
                                    let eff_hand = if has_overlays {
                                        hand_buf = *hand;
                                        overlays.apply_hand(&mut hand_buf, &mut rec);
                                        &hand_buf
                                    } else {
                                        hand
                                    };
                                    if !dist_hand_precheck(eff_hand, &rec, def, batch, global_filter) {
                                        continue;
                                    }
                                    let base = hp_offsets[h_local] as usize;
                                    let cap = (hp_offsets[h_local + 1] as usize).saturating_sub(base);
                                    let cur = hand_counts[h_local] as usize;
                                    if cur < cap && cur < 255 {
                                        if let Some(slot) = hand_order_players.get_mut(base + cur) {
                                            *slot = rec;
                                            hand_counts[h_local] = (cur + 1) as u8;
                                            continue;
                                        }
                                    }
                                    overflow_recs.push(rec);
                                }
                            },
                        )?;
                        if cancelled {
                            return Err(StatsError::Cancelled);
                        }

                        let is_v2 = seg.is_v2();
                        let mut super_start = 0usize;
                        let mut stage_targets: Vec<PlayerHandRec> = Vec::new();
                        while super_start < n_blocks {
                            if poll_cancel(cancel_flag, is_cancelled) {
                                return Err(StatsError::Cancelled);
                            }
                            let nominal_end =
                                (super_start + POOL_EVENT_SUPERCHUNK_BLOCKS).min(n_blocks);
                            let mut any_need = false;
                            let mut any_events = false;
                            for b_idx in super_start..nominal_end {
                                if let Some((hs, he)) = seg.event_block_hand_range(b_idx) {
                                    for h_idx in hs..he {
                                        if hand_counts[h_idx] > 0 {
                                            any_need = true;
                                            if hands[h_idx].event_count > 0 {
                                                any_events = true;
                                                break;
                                            }
                                        }
                                    }
                                    if any_events {
                                        break;
                                    }
                                }
                            }
                            if !any_need {
                                super_start = nominal_end;
                                continue;
                            }

                            let super_res = if is_v2 && any_events {
                                seg.read_event_superchunk_raw(
                                    super_start,
                                    nominal_end - super_start,
                                    &mut ev_raw_buf,
                                )?
                            } else {
                                None
                            };
                            let (chunk_end, super_base_off, super_raw_len, use_super) =
                                match super_res {
                                    Some((actual_end, base_off, raw_len))
                                        if actual_end > super_start =>
                                    {
                                        (actual_end.min(nominal_end), base_off, raw_len, true)
                                    }
                                    _ => (
                                        if is_v2 && any_events {
                                            super_start + 1
                                        } else {
                                            nominal_end
                                        },
                                        0,
                                        0,
                                        false,
                                    ),
                                };

                            for blk_idx in super_start..chunk_end {
                                if poll_cancel(cancel_flag, is_cancelled) {
                                    return Err(StatsError::Cancelled);
                                }
                                let Some((h_start, h_end)) = seg.event_block_hand_range(blk_idx)
                                else {
                                    continue;
                                };
                                let mut blk_loaded = false;
                                let mut base_ev_off = 0u64;
                                let mut ev_len = 0usize;
                                for h_idx in h_start..h_end {
                                    if ((h_idx - h_start) & 63) == 0
                                        && poll_cancel(cancel_flag, is_cancelled)
                                    {
                                        return Err(StatsError::Cancelled);
                                    }
                                    let cnt = hand_counts[h_idx] as usize;
                                    if cnt == 0 {
                                        continue;
                                    }
                                    let raw_hand = &hands[h_idx];
                                    let mut hand_buf;
                                    let hand = if has_overlays {
                                        hand_buf = *raw_hand;
                                        overlays.apply_ev_to_hand_flags(&mut hand_buf);
                                        &hand_buf
                                    } else {
                                        raw_hand
                                    };
                                    let base = hp_offsets[h_idx] as usize;
                                    let targets = &hand_order_players[base..base + cnt];
                                    let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                                        &[]
                                    } else if !is_v2 {
                                        seg.try_hand_events_v1(hand)?
                                    } else {
                                        if !blk_loaded {
                                            if poll_cancel(cancel_flag, is_cancelled) {
                                                return Err(StatsError::Cancelled);
                                            }
                                            let loaded = if use_super {
                                                seg.decompress_event_block_from_superchunk(
                                                    blk_idx,
                                                    super_base_off,
                                                    &ev_raw_buf[..super_raw_len],
                                                    &mut ev_buf,
                                                )?
                                            } else {
                                                seg.read_event_block_into(blk_idx, &mut ev_buf)?
                                            };
                                            if let Some((_, _, boff, len)) = loaded {
                                                base_ev_off = boff;
                                                ev_len = len;
                                            }
                                            blk_loaded = true;
                                        }
                                        let rs =
                                            hand.event_offset.saturating_sub(base_ev_off) as usize;
                                        let re = rs.saturating_add(hand.event_count as usize);
                                        ev_buf[..ev_len].get(rs..re).unwrap_or(&[])
                                    };
                                    let hand_bounties = crate::stage_filter::seg_hand_bounties(
                                        need_bounties,
                                        hand,
                                        Some(&seg_bounties),
                                        h_idx as u32,
                                    );
                                    if stage_base.is_some() {
                                        let (t_sum, t_cnt, t_mask) =
                                            crate::stage_filter::compute_hand_table_stack_sum_mask(
                                                ev_slice,
                                            );
                                        stage_targets.clear();
                                        for rec in targets {
                                            let avg_st =
                                                crate::stage_filter::finish_avg_table_stack_units(
                                                    rec, t_sum, t_cnt, t_mask,
                                                );
                                            if crate::stage_filter::passes_stage_x_filter(
                                                stage_base,
                                                seg,
                                                hand,
                                                rec,
                                                avg_st,
                                                global_filter,
                                            ) {
                                                stage_targets.push(*rec);
                                            }
                                        }
                                        if !stage_targets.is_empty() {
                                            eval_dist_seats_multi_or_single(
                                                seg_id,
                                                hand,
                                                &stage_targets,
                                                ev_slice,
                                                def,
                                                batch,
                                                global_filter,
                                                replay_opts,
                                                hand_bounties,
                                                req,
                                                inline_dd,
                                                &mut multi,
                                                &mut local_st,
                                                &mut eligible_buf,
                                            );
                                        }
                                    } else {
                                        eval_dist_seats_multi_or_single(
                                            seg_id,
                                            hand,
                                            targets,
                                            ev_slice,
                                            def,
                                            batch,
                                            global_filter,
                                            replay_opts,
                                            hand_bounties,
                                            req,
                                            inline_dd,
                                            &mut multi,
                                            &mut local_st,
                                            &mut eligible_buf,
                                        );
                                    }
                                }
                            }
                            super_start = chunk_end;
                        }

                        if !overflow_recs.is_empty() {
                            overflow_recs
                                .sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
                            let mut ov_cursor = EventCursor::new(seg, &mut ev_buf, None);
                            for (idx_o, rec) in overflow_recs.iter().enumerate() {
                                if (idx_o & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                                    return Err(StatsError::Cancelled);
                                }
                                let Some(raw_hand) = hands.get(rec.hand_local_idx as usize) else {
                                    continue;
                                };
                                let mut hand_buf;
                                let hand = if has_overlays {
                                    hand_buf = *raw_hand;
                                    overlays.apply_ev_to_hand_flags(&mut hand_buf);
                                    &hand_buf
                                } else {
                                    raw_hand
                                };
                                let ev_slice = ov_cursor.read(rec.hand_local_idx, || {
                                    poll_cancel(cancel_flag, is_cancelled)
                                })?;
                                if stage_base.is_some() {
                                    let avg_st = crate::stage_filter::compute_avg_table_stack_units(
                                        rec, ev_slice,
                                    );
                                    if !crate::stage_filter::passes_stage_x_filter(
                                        stage_base,
                                        seg,
                                        hand,
                                        rec,
                                        avg_st,
                                        global_filter,
                                    ) {
                                        continue;
                                    }
                                }
                                let hand_bounties = if need_bounties && hand.has_bounty() {
                                    seg_bounties.get(rec.hand_local_idx as usize)
                                } else {
                                    None
                                };
                                eval_dist_hand(
                                    seg_id,
                                    hand,
                                    rec,
                                    ev_slice,
                                    def,
                                    batch,
                                    global_filter,
                                    replay_opts,
                                    hand_bounties,
                                    req,
                                    inline_dd,
                                    &mut multi.scratch,
                                    &mut local_st,
                                );
                            }
                        }

                        Ok((
                            local_st,
                            multi,
                            blk_buf,
                            raw_chunk,
                            hand_order_players,
                            hand_counts,
                            overflow_recs,
                            eligible_buf,
                            ev_raw_buf,
                            ev_buf,
                        ))
                    },
                )
                .map(|res| res.map(|(s, _, _, _, _, _, _, _, _, _)| s))
                .try_reduce(
                    || DistState::new(req, dd_cap),
                    |mut a, b| {
                        a.merge(&b, req.max_sample_hands);
                        Ok(a)
                    },
                )
        })?;
        st.merge(&part_st, req.max_sample_hands);
    }

    let mut players_buf_reuse: Vec<PlayerHandRec> = Vec::new();
    for seg in fallback_segs {
        if poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        let seg_id = seg.header().segment_id;
        let hands = seg.hands();
        if let Some((hp_offsets, hp_positions)) = seg.checked_hand_players_index()? {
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
                let mut stage_targets: Vec<PlayerHandRec> = Vec::new();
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
                        if !crate::stage_filter::passes_mystery_phase_filter(
                            mystery_starts,
                            seg,
                            hand,
                            h_idx as u32,
                            global_filter,
                        ) {
                            continue;
                        }
                        let p_start = hp_offsets[h_idx] as usize;
                        let p_end = hp_offsets[h_idx + 1] as usize;
                        targets_buf.clear();
                        let need_b_here = batch.needs_opp_bounty && hand.has_bounty();
                        let mut hand_bounties_arr = [0i64; 16];
                        for &pos in hp_positions.get(p_start..p_end).unwrap_or(&[]) {
                            let Some(&raw_rec) = players_buf.get(pos as usize) else {
                                continue;
                            };
                            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                continue;
                            }
                            if need_b_here && raw_rec.seat_idx < 16 && raw_rec.bounty_units > 0 {
                                hand_bounties_arr[raw_rec.seat_idx as usize] = raw_rec.bounty_units;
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
                            if has_overlays {
                                if !global_filter.matches_hand_pre_overlay(hand, &raw_rec) {
                                    continue;
                                }
                            } else if !global_filter.matches_hand(hand, &raw_rec) {
                                continue;
                            }
                            let mut rec = raw_rec;
                            let mut hand_buf;
                            let eff_hand = if has_overlays {
                                hand_buf = *hand;
                                overlays.apply_hand(&mut hand_buf, &mut rec);
                                &hand_buf
                            } else {
                                hand
                            };
                            if dist_hand_precheck(eff_hand, &rec, def, batch, global_filter) {
                                targets_buf.push(rec);
                            }
                        }
                        if targets_buf.is_empty() {
                            continue;
                        }
                        let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                            &[]
                        } else if !is_v2 {
                            seg.try_hand_events_v1(hand)?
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
                        let mut hand_buf;
                        let eff_hand = if has_overlays {
                            hand_buf = *hand;
                            overlays.apply_ev_to_hand_flags(&mut hand_buf);
                            &hand_buf
                        } else {
                            hand
                        };
                        let hand_bounties = crate::stage_filter::seg_hand_bounties(
                            need_b_here,
                            eff_hand,
                            Some(&hand_bounties_arr).map(std::slice::from_ref),
                            0,
                        );
                        if stage_base.is_some() {
                            let (t_sum, t_cnt, t_mask) =
                                crate::stage_filter::compute_hand_table_stack_sum_mask(ev_slice);
                            stage_targets.clear();
                            for rec in targets_buf.iter() {
                                let avg_st = crate::stage_filter::finish_avg_table_stack_units(
                                    rec, t_sum, t_cnt, t_mask,
                                );
                                if crate::stage_filter::passes_stage_x_filter(
                                    stage_base,
                                    seg,
                                    eff_hand,
                                    rec,
                                    avg_st,
                                    global_filter,
                                ) {
                                    stage_targets.push(*rec);
                                }
                            }
                            if !stage_targets.is_empty() {
                                eval_dist_seats_multi_or_single(
                                    seg_id,
                                    eff_hand,
                                    &stage_targets,
                                    ev_slice,
                                    def,
                                    batch,
                                    global_filter,
                                    replay_opts,
                                    hand_bounties,
                                    req,
                                    inline_dd,
                                    multi,
                                    local_st,
                                    eligible_buf,
                                );
                            }
                        } else {
                            eval_dist_seats_multi_or_single(
                                seg_id,
                                eff_hand,
                                targets_buf,
                                ev_slice,
                                def,
                                batch,
                                global_filter,
                                replay_opts,
                                hand_bounties,
                                req,
                                inline_dd,
                                multi,
                                local_st,
                                eligible_buf,
                            );
                        }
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
                                    DistState::new(req, dd_cap),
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
                            || DistState::new(req, dd_cap),
                            |mut a, b| {
                                a.merge(&b, req.max_sample_hands);
                                Ok(a)
                            },
                        )
                })?
            } else {
                let mut state = (
                    DistState::new(req, dd_cap),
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
            let seg_bounties = if batch.needs_opp_bounty {
                crate::stage_filter::build_pool_seg_bounties(
                    seg,
                    has_tombstones,
                    tombstoned,
                    cancel_flag,
                    is_cancelled,
                )?
            } else {
                None
            };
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
                if !crate::stage_filter::passes_mystery_phase_filter(
                    mystery_starts,
                    seg,
                    hand,
                    raw_rec.hand_local_idx,
                    global_filter,
                ) {
                    continue;
                }
                if has_overlays {
                    if !global_filter.matches_hand_pre_overlay(hand, &raw_rec) {
                        continue;
                    }
                } else if !global_filter.matches_hand(hand, &raw_rec) {
                    continue;
                }
                let mut rec = raw_rec;
                let mut hand_buf;
                let eff_hand = if has_overlays {
                    hand_buf = *hand;
                    overlays.apply_hand(&mut hand_buf, &mut rec);
                    if !global_filter.matches_overlay_hand_flags(hand_buf.flags) {
                        continue;
                    }
                    &hand_buf
                } else {
                    hand
                };
                if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                    continue;
                }
                let hand_bounties = crate::stage_filter::seg_hand_bounties(
                    batch.needs_opp_bounty,
                    eff_hand,
                    seg_bounties.as_deref(),
                    rec.hand_local_idx,
                );
                seg.with_hand_events(eff_hand, |events| {
                    if stage_base.is_some() {
                        let avg_st =
                            crate::stage_filter::compute_avg_table_stack_units(&rec, events);
                        if !crate::stage_filter::passes_stage_x_filter(
                            stage_base,
                            seg,
                            eff_hand,
                            &rec,
                            avg_st,
                            global_filter,
                        ) {
                            return;
                        }
                    }
                    eval_dist_hand(
                        seg_id,
                        eff_hand,
                        &rec,
                        events,
                        def,
                        batch,
                        global_filter,
                        replay_opts,
                        hand_bounties,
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
    let ev_pending = db.has_ev_overlay_backfill_pending();
    if ev_pending && def.membership_depends_on_ev() {
        let mut empty_stat = StatAccumulator::default().into_result_with_mask(def, 0);
        redact_stat_result_for_pending_ev(&mut empty_stat, true, true);
        let empty_dd = inline_dd.map(|spec| HandDrilldownResult {
            stat_id: def.id.clone(),
            set: spec.set,
            minus_stat_id: None,
            resolved_dependency_stats: vec![def.id.clone()],
            total_count: 0,
            total_is_lower_bound: false,
            limit: spec.limit,
            offset: spec.offset,
            hands: Vec::new(),
            ev_pending: true,
        });
        let histograms = req
            .histograms
            .iter()
            .map(|h| HistAcc::new(h).finish(0, false))
            .collect();
        return Ok((
            CellDistribution {
                stat_scope: def.scope,
                stat: empty_stat,
                extended: ExtendedStatSummary::default(),
                histograms,
                matrix: Matrix13x13::empty(),
                categories: PostflopCategoryBreakdown::empty(),
                postflop_diagram: PostflopDiagram19::empty(),
                ev_pending: true,
            },
            empty_dd,
        ));
    }
    let batch = CompiledBatch::compile(std::slice::from_ref(def));
    let replay_cache = match subject {
        Subject::SinglePlayer(id) => cache.map(|c| (c, *id)),
        _ => None,
    };
    let global_filter = query.compile(subject);
    if global_filter.impossible {
        let mut empty_stat = StatAccumulator::default().into_result_with_mask(def, 0);
        if ev_pending {
            redact_stat_result_for_pending_ev(
                &mut empty_stat,
                def.depends_on_ev(),
                def.membership_depends_on_ev(),
            );
        }
        let empty_dd = inline_dd.map(|spec| HandDrilldownResult {
            stat_id: def.id.clone(),
            set: spec.set,
            minus_stat_id: None,
            resolved_dependency_stats: vec![def.id.clone()],
            total_count: 0,
            total_is_lower_bound: false,
            limit: spec.limit,
            offset: spec.offset,
            hands: Vec::new(),
            ev_pending,
        });
        let histograms = req
            .histograms
            .iter()
            .map(|h| HistAcc::new(h).finish(0, false))
            .collect();
        return Ok((
            CellDistribution {
                stat_scope: def.scope,
                stat: empty_stat,
                extended: ExtendedStatSummary::default(),
                histograms,
                matrix: Matrix13x13::empty(),
                categories: PostflopCategoryBreakdown::empty(),
                postflop_diagram: PostflopDiagram19::empty(),
                ev_pending,
            },
            empty_dd,
        ));
    }
    let replay_opts = batch.replay_opts_for_filter(&global_filter);
    let tombstoned = load_tombstoned_set(db)?;
    let has_tombstones = !tombstoned.is_empty();
    let has_overlays = db_has_live_overlays(db);
    let cancel_flag = AtomicBool::new(false);
    let dd_cap = inline_dd.map_or(0, InlineDrilldownSpec::retain_cap);
    let cancel_opt: Option<&(dyn Fn() -> bool + Sync)> = Some(is_cancelled);
    let stage_base = crate::stage_filter::resolve_stage_base_stacks(
        db,
        subject,
        global_filter.min_stage_x,
        global_filter.max_stage_x,
        &tombstoned,
        cancel_opt,
    )?;
    let stage_base_ref = stage_base.as_ref();
    let mystery_starts = crate::stage_filter::resolve_mystery_bounty_starts(
        db,
        global_filter.mystery_bounty_phase,
        &tombstoned,
        cancel_opt,
    )?;
    let mystery_starts_ref = mystery_starts.as_deref();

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

    let mut state = match subject.explicit_members() {
        Some(members) => {
            // Fast pre-decompression batch scan grouped BY SEGMENT:
            // - Each 4,096-rec `player_hands.zst` block decompressed AT MOST ONCE per segment
            // - Each 256-hand `events.zst` block decompressed AT MOST ONCE into a reusable buffer
            // - Block-aligned intra-segment parallelism when few segments exist (e.g. 1-segment DBs)!
            let overlays = db.card_overlay_view();
            let room_checker = MemberRoomChecker::from_members(db, &members)?;
            let seg_groups = collect_seg_groups_from_slice(
                db,
                db.segments(),
                &members,
                &global_filter,
                has_tombstones,
                &tombstoned,
            )?;

            if seg_groups.is_empty() {
                DistState::new(req, dd_cap)
            } else if seg_groups.len() <= 8 {
                let mut total_st = DistState::new(req, dd_cap);
                for (seg, seg_members) in seg_groups {
                    if poll_cancel(&cancel_flag, is_cancelled) {
                        return Err(StatsError::Cancelled);
                    }
                    if stage_base_ref.is_some() && !seg.has_tournament_hashes() {
                        continue;
                    }
                    let seg_id = seg.header().segment_id;
                    let hands = seg.hands();
                    let corrupt_found = AtomicBool::new(false);
                    let mut recs = db.read_multi_player_hands_checked(
                        seg,
                        &seg_members,
                        req_pf_flags,
                        true,
                        Some(&cancel_flag),
                        |raw_rec, min_ts, max_ts| {
                            if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                return false;
                            }
                            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                corrupt_found.store(true, Ordering::Relaxed);
                                return false;
                            };
                            if !room_checker.matches(raw_rec.player_id, hand.room_id) {
                                corrupt_found.store(true, Ordering::Relaxed);
                                return false;
                            }
                            if hand.board_lens[0] < req_min_board {
                                return false;
                            }
                            if !crate::stage_filter::passes_mystery_phase_filter(
                                mystery_starts_ref,
                                seg,
                                hand,
                                raw_rec.hand_local_idx,
                                &global_filter,
                            ) {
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
                                if !global_filter.matches_hand_pre_overlay(hand, raw_rec) {
                                    return false;
                                }
                            } else if !global_filter.matches_hand(hand, raw_rec) {
                                return false;
                            }
                            true
                        },
                    )?;
                    if corrupt_found.load(Ordering::Relaxed) {
                        return Err(vm_segment_corrupt_err(seg));
                    }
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
                    let csr_bounties = if batch.needs_opp_bounty {
                        crate::stage_filter::build_csr_hand_bounties(
                            seg,
                            &recs,
                            has_tombstones,
                            &tombstoned,
                            &cancel_flag,
                            is_cancelled,
                        )?
                    } else {
                        None
                    };
                    let csr_bounties_ref = csr_bounties.as_ref();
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
                                    || (DistState::new(req, dd_cap), HandScratch::new(), Vec::<EventV2Rec>::new()),
                                    |(mut st, mut scratch, mut ev_buf), (rs, re)| -> Result<_> {
                                        if poll_cancel(&cancel_flag, is_cancelled) {
                                            return Err(StatsError::Cancelled);
                                        }
                                        let mut cursor = EventCursor::new(seg, &mut ev_buf, replay_cache);
                                        if let Some(last) = recs[rs..re].last() {
                                            cursor = cursor.with_max_block(seg.event_block_for_hand_idx(last.hand_local_idx));
                                        }
                                        for (idx_r, &raw_rec) in recs[rs..re].iter().enumerate() {
                                            if (idx_r & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                                                return Err(StatsError::Cancelled);
                                            }
                                            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                                continue;
                                            };
                                            let mut rec = raw_rec;
                                            let mut hand_buf;
                                            let eff_hand = if has_overlays {
                                                hand_buf = *hand;
                                                overlays.apply_hand(&mut hand_buf, &mut rec);
                                                if !global_filter.matches_overlay_hand_flags(hand_buf.flags) {
                                                    continue;
                                                }
                                                if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                                    continue;
                                                }
                                                &hand_buf
                                            } else {
                                                hand
                                            };
                                            let ev_slice = cursor.read(raw_rec.hand_local_idx, || {
                                                poll_cancel(&cancel_flag, is_cancelled)
                                            })?;
                                            if stage_base_ref.is_some() {
                                                let avg_st = crate::stage_filter::compute_avg_table_stack_units(&rec, ev_slice);
                                                if !crate::stage_filter::passes_stage_x_filter(
                                                    stage_base_ref,
                                                    seg,
                                                    eff_hand,
                                                    &rec,
                                                    avg_st,
                                                    &global_filter,
                                                ) {
                                                    continue;
                                                }
                                            }
                                            let hand_bounties = crate::stage_filter::csr_hand_bounties(
                                                batch.needs_opp_bounty,
                                                eff_hand,
                                                csr_bounties_ref,
                                                raw_rec.hand_local_idx,
                                            );
                                            eval_dist_hand(
                                                seg_id,
                                                eff_hand,
                                                &rec,
                                                ev_slice,
                                                def,
                                                &batch,
                                                &global_filter,
                                                replay_opts,
                                                hand_bounties,
                                                req,
                                                inline_dd,
                                                &mut scratch,
                                                &mut st,
                                            );
                                        }
                                        Ok((st, scratch, ev_buf))
                                    },
                                )
                                .map(|res| res.map(|(s, _, _)| s))
                                .try_reduce(
                                    || DistState::new(req, dd_cap),
                                    |mut a, b| {
                                        a.merge(&b, req.max_sample_hands);
                                        Ok(a)
                                    },
                                )
                        })?;
                        total_st.merge(&seg_st, req.max_sample_hands);
                    } else {
                        let mut scratch = HandScratch::new();
                        let mut ev_buf: Vec<EventV2Rec> = Vec::new();
                        let mut cursor = EventCursor::new(seg, &mut ev_buf, replay_cache);
                        for (idx_r, raw_rec) in recs.into_iter().enumerate() {
                            if (idx_r & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                                return Err(StatsError::Cancelled);
                            }
                            let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                continue;
                            };
                            let mut rec = raw_rec;
                            let mut hand_buf;
                            let eff_hand = if has_overlays {
                                hand_buf = *hand;
                                overlays.apply_hand(&mut hand_buf, &mut rec);
                                if !global_filter.matches_overlay_hand_flags(hand_buf.flags) {
                                    continue;
                                }
                                if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                    continue;
                                }
                                &hand_buf
                            } else {
                                hand
                            };
                            let ev_slice = cursor.read(raw_rec.hand_local_idx, || {
                                poll_cancel(&cancel_flag, is_cancelled)
                            })?;
                            if stage_base_ref.is_some() {
                                let avg_st = crate::stage_filter::compute_avg_table_stack_units(&rec, ev_slice);
                                if !crate::stage_filter::passes_stage_x_filter(
                                    stage_base_ref,
                                    seg,
                                    eff_hand,
                                    &rec,
                                    avg_st,
                                    &global_filter,
                                ) {
                                    continue;
                                }
                            }
                            let hand_bounties = crate::stage_filter::csr_hand_bounties(
                                batch.needs_opp_bounty,
                                eff_hand,
                                csr_bounties_ref,
                                raw_rec.hand_local_idx,
                            );
                            eval_dist_hand(
                                seg_id,
                                eff_hand,
                                &rec,
                                ev_slice,
                                def,
                                &batch,
                                &global_filter,
                                replay_opts,
                                hand_bounties,
                                req,
                                inline_dd,
                                &mut scratch,
                                &mut total_st,
                            );
                        }
                    }
                }
                total_st
            } else {
                stats_pool().install(|| {
                    seg_groups
                        .into_par_iter()
                        .try_fold(
                            || (DistState::new(req, dd_cap), HandScratch::new(), Vec::<EventV2Rec>::new()),
                            |(mut st, mut scratch, mut ev_buf), (seg, seg_members)| -> Result<_> {
                                if poll_cancel(&cancel_flag, is_cancelled) {
                                    return Err(StatsError::Cancelled);
                                }
                                if stage_base_ref.is_some() && !seg.has_tournament_hashes() {
                                    return Ok((st, scratch, ev_buf));
                                }
                                let seg_id = seg.header().segment_id;
                                let hands = seg.hands();
                                let mut cursor = EventCursor::new(seg, &mut ev_buf, replay_cache);
                                let corrupt_found = AtomicBool::new(false);
                                let mut recs = db.read_multi_player_hands_checked(
                                    seg,
                                    &seg_members,
                                    req_pf_flags,
                                    false,
                                    Some(&cancel_flag),
                                    |raw_rec, min_ts, max_ts| {
                                        if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                            return false;
                                        }
                                        let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                            corrupt_found.store(true, Ordering::Relaxed);
                                            return false;
                                        };
                                        if !room_checker.matches(raw_rec.player_id, hand.room_id) {
                                            corrupt_found.store(true, Ordering::Relaxed);
                                            return false;
                                        }
                                        if hand.board_lens[0] < req_min_board {
                                            return false;
                                        }
                                        if !crate::stage_filter::passes_mystery_phase_filter(
                                            mystery_starts_ref,
                                            seg,
                                            hand,
                                            raw_rec.hand_local_idx,
                                            &global_filter,
                                        ) {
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
                                            if !global_filter.matches_hand_pre_overlay(hand, raw_rec) {
                                                return false;
                                            }
                                        } else if !global_filter.matches_hand(hand, raw_rec) {
                                            return false;
                                        }
                                        true
                                    },
                                )?;
                                if corrupt_found.load(Ordering::Relaxed) {
                                    return Err(vm_segment_corrupt_err(seg));
                                }
                                if seg_members.len() > 1 {
                                    recs.sort_unstable_by_key(|r| {
                                        (r.hand_local_idx, r.player_id, r.seat_idx)
                                    });
                                    recs.dedup_by_key(|r| {
                                        (r.hand_local_idx, r.player_id, r.seat_idx)
                                    });
                                }
                                let csr_bounties = if batch.needs_opp_bounty {
                                    crate::stage_filter::build_csr_hand_bounties(
                                        seg,
                                        &recs,
                                        has_tombstones,
                                        &tombstoned,
                                        &cancel_flag,
                                        is_cancelled,
                                    )?
                                } else {
                                    None
                                };
                                let csr_bounties_ref = csr_bounties.as_ref();
                                for (idx_r, raw_rec) in recs.into_iter().enumerate() {
                                    if (idx_r & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                                        return Err(StatsError::Cancelled);
                                    }
                                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                        continue;
                                    };
                                    let mut rec = raw_rec;
                                    let mut hand_buf;
                                    let eff_hand = if has_overlays {
                                        hand_buf = *hand;
                                        overlays.apply_hand(&mut hand_buf, &mut rec);
                                        if !global_filter.matches_overlay_hand_flags(hand_buf.flags) {
                                            continue;
                                        }
                                        if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                            continue;
                                        }
                                        &hand_buf
                                    } else {
                                        hand
                                    };
                                    let ev_slice = cursor.read(raw_rec.hand_local_idx, || {
                                        poll_cancel(&cancel_flag, is_cancelled)
                                    })?;
                                    if stage_base_ref.is_some() {
                                        let avg_st = crate::stage_filter::compute_avg_table_stack_units(&rec, ev_slice);
                                        if !crate::stage_filter::passes_stage_x_filter(
                                            stage_base_ref,
                                            seg,
                                            eff_hand,
                                            &rec,
                                            avg_st,
                                            &global_filter,
                                        ) {
                                            continue;
                                        }
                                    }
                                    let hand_bounties = crate::stage_filter::csr_hand_bounties(
                                        batch.needs_opp_bounty,
                                        eff_hand,
                                        csr_bounties_ref,
                                        raw_rec.hand_local_idx,
                                    );
                                    eval_dist_hand(
                                        seg_id,
                                        eff_hand,
                                        &rec,
                                        ev_slice,
                                        def,
                                        &batch,
                                        &global_filter,
                                        replay_opts,
                                        hand_bounties,
                                        req,
                                        inline_dd,
                                        &mut scratch,
                                        &mut st,
                                    );
                                }
                                Ok((st, scratch, ev_buf))
                            },
                        )
                        .map(|res| res.map(|(s, _, _)| s))
                        .try_reduce(
                            || DistState::new(req, dd_cap),
                            |mut a, b| {
                                a.merge(&b, req.max_sample_hands);
                                Ok(a)
                            },
                        )
                })?
            }
        }
        None => scan_pool_dist_segments(
            db,
            def,
            &batch,
            &global_filter,
            stage_base_ref,
            mystery_starts_ref,
            req,
            inline_dd,
            dd_cap,
            has_tombstones,
            &tombstoned,
            has_overlays,
            req_pf_flags,
            req_min_board,
            req_pos_mask,
            &cancel_flag,
            is_cancelled,
        )?,
    };

    let total_opps = state.acc.opps;
    let mut stat = state
        .acc
        .into_result_with_mask(def, batch.stats[0].street_ev_mask());
    stat.won_any_pot_cases = state.extended.won_hand_cases;
    stat.went_to_sd_cases = state.extended.went_to_sd_cases;
    stat.won_at_sd_cases = state.extended.won_at_sd_cases;
    let use_facing = stat_uses_facing_histogram(def, &state.hists, &state.facing_hists, total_opps);
    let mut dd_opt = inline_dd.map(|spec| {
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
            ev_pending,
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

    let mut dist = CellDistribution {
        stat_scope: def.scope,
        stat,
        extended: state.extended,
        histograms,
        matrix: state.matrix,
        categories: state.categories,
        postflop_diagram: state.postflop_diagram,
        ev_pending,
    };
    if ev_pending {
        redact_distribution_and_dd_for_pending_ev(
            &mut dist,
            &mut dd_opt,
            def.depends_on_ev(),
            def.membership_depends_on_ev(),
        );
    }
    Ok((dist, dd_opt))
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

/// Serialize a [`CellDistribution`] to API/FFI JSON, converting pending EV placeholders into `null`.
pub fn cell_distribution_to_api_json(dist: &CellDistribution) -> serde_json::Value {
    let pending = dist.ev_pending || dist.stat.ev_pending;
    let mut val = serde_json::to_value(dist).unwrap_or_else(|_| serde_json::json!({}));
    if pending {
        if let Some(obj) = val.as_object_mut() {
            obj.insert("ev_pending".to_string(), serde_json::Value::Bool(true));
            obj.insert(
                "stat".to_string(),
                crate::vm::stat_result_to_api_json(&dist.stat),
            );
            if let Some(ext) = obj.get_mut("extended").and_then(|v| v.as_object_mut()) {
                ext.insert("weak_ev_bb_sum".to_string(), serde_json::Value::Null);
            }
            if let Some(hists) = obj.get_mut("histograms").and_then(|v| v.as_array_mut()) {
                for h in hists {
                    if let Some(buckets) = h.get_mut("buckets").and_then(|v| v.as_array_mut()) {
                        for b in buckets {
                            if let Some(bo) = b.as_object_mut() {
                                bo.insert(
                                    "ev_from_node_bb_sum".to_string(),
                                    serde_json::Value::Null,
                                );
                            }
                        }
                    }
                }
            }
            if let Some(cells) = obj
                .get_mut("matrix")
                .and_then(|v| v.get_mut("cells"))
                .and_then(|v| v.as_array_mut())
            {
                for c in cells {
                    if let Some(co) = c.as_object_mut() {
                        co.insert("ev_bb_sum".to_string(), serde_json::Value::Null);
                        co.insert("action_ev_bb_sum".to_string(), serde_json::Value::Null);
                    }
                }
            }
            if let Some(cats) = obj
                .get_mut("categories")
                .and_then(|v| v.get_mut("categories"))
                .and_then(|v| v.as_array_mut())
            {
                for c in cats {
                    if let Some(co) = c.as_object_mut() {
                        co.insert("ev_bb_sum".to_string(), serde_json::Value::Null);
                        co.insert("action_ev_bb_sum".to_string(), serde_json::Value::Null);
                    }
                }
            }
            if let Some(classes) = obj
                .get_mut("postflop_diagram")
                .and_then(|v| v.get_mut("classes"))
                .and_then(|v| v.as_array_mut())
            {
                for cls in classes {
                    if let Some(co) = cls.as_object_mut() {
                        co.insert("ev_from_node_bb_sum".to_string(), serde_json::Value::Null);
                    }
                }
            }
        }
    }
    val
}
