use crate::error::{Result, StatsError};
use crate::query::{
    canonical_hero_position, AliasMember, AllInMode, CompiledFilter, QueryFilter, StackBasis,
    Subject,
};
use crate::vm_index::{
    db_max_player_id_fast, dense_slab_budget_per_thread, CompactAccSink, CompactFreqAcc,
    EligibleFilter, PlayerAccSink, SubjectRouter,
};
pub use crate::vm_index::{CompactPerPlayerResult, CompactStatCell, MultiSubjectQuery};
use pd_equity::classify::{
    classify_hand, classify_omaha_made, omaha_draws, unpack_draws, unpack_hand_class,
    unpack_postflop_category, OmahaMade,
};
use pd_equity::ffi::{eval_cards, score_category};
use pd_equity::plo::eval_omaha_best_combo;
use pd_model::{
    ev_flags, hand_flags, pf_flags, ratio_bp, ActionKind, Card, EventV2Rec, GameFormat, GameType,
    HandRec, PlayerHandRec, Position, Street, Units, UNIT_SCALE,
};
use pd_storage::segment::{EventCursor, PlayerEventCache};
use pd_storage::{Database, SegmentReader};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// Parallel thread pool for stat scans (up to 20 threads on 32-thread CPUs, keeping headroom <= 70%).
pub(crate) fn stats_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map(|n| ((n.get() * 2) / 3).clamp(4, 20))
            .unwrap_or(4);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .stack_size(8 * 1024 * 1024)
            .thread_name(|i| format!("pd-stats-{i}"))
            .build()
            .expect("failed to build pd-stats thread pool")
    })
}

#[inline]
pub(crate) fn match_segment_members(
    seg: &SegmentReader,
    members: &[AliasMember],
    global_filter: &CompiledFilter,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
) -> Option<Vec<(u64, Option<i64>, Option<i64>)>> {
    let hdr = seg.header();
    if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
        return None;
    }
    if !global_filter.segment_may_match(hdr) {
        return None;
    }
    let mut seg_members: Vec<(u64, Option<i64>, Option<i64>)> = Vec::new();
    for m in members {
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
    if seg_members.is_empty() {
        None
    } else {
        Some(seg_members)
    }
}

pub(crate) fn collect_seg_groups_from_slice<'a>(
    segments: &'a [SegmentReader],
    members: &[AliasMember],
    global_filter: &CompiledFilter,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
) -> Vec<(&'a SegmentReader, Vec<(u64, Option<i64>, Option<i64>)>)> {
    if segments.len() >= 256 {
        stats_pool().install(|| {
            segments
                .par_iter()
                .filter_map(|seg| {
                    match_segment_members(seg, members, global_filter, has_tombstones, tombstoned)
                        .map(|m| (seg, m))
                })
                .collect()
        })
    } else {
        segments
            .iter()
            .filter_map(|seg| {
                match_segment_members(seg, members, global_filter, has_tombstones, tombstoned)
                    .map(|m| (seg, m))
            })
            .collect()
    }
}

pub(crate) fn collect_seg_groups_from_refs<'a>(
    seg_refs: &[&'a SegmentReader],
    members: &[AliasMember],
    global_filter: &CompiledFilter,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
) -> Vec<(&'a SegmentReader, Vec<(u64, Option<i64>, Option<i64>)>)> {
    if seg_refs.len() >= 256 {
        stats_pool().install(|| {
            seg_refs
                .par_iter()
                .copied()
                .filter_map(|seg| {
                    match_segment_members(seg, members, global_filter, has_tombstones, tombstoned)
                        .map(|m| (seg, m))
                })
                .collect()
        })
    } else {
        seg_refs
            .iter()
            .copied()
            .filter_map(|seg| {
                match_segment_members(seg, members, global_filter, has_tombstones, tombstoned)
                    .map(|m| (seg, m))
            })
            .collect()
    }
}

// ============================================================================
// Core Stat Scope, Action Masks, Pot Type, Line Matching (UNLIMITED STEPS!)
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum StatScope {
    Hand,
    Preflop,
    Flop,
    Turn,
    River,
    Postflop,
    AnyDecision,
}

impl StatScope {
    #[inline]
    pub const fn matches_street(self, street: Street) -> bool {
        match self {
            Self::Hand => false,
            Self::Preflop => matches!(street, Street::Preflop),
            Self::Flop => matches!(street, Street::Flop),
            Self::Turn => matches!(street, Street::Turn),
            Self::River => matches!(street, Street::River),
            Self::Postflop => matches!(street, Street::Flop | Street::Turn | Street::River),
            Self::AnyDecision => street.is_betting_street(),
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PotType {
    Limp = 0,
    Srp = 1,
    Iso = 2,
    ThreeBetPot = 3,
    FourBetPlusPot = 4,
}

/// Compact bitmask over decision actions (`Fold / Check / Call / Bet / Raise`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ActionMask(pub u8);

impl ActionMask {
    pub const FOLD: Self = Self(1 << 0);
    pub const CHECK: Self = Self(1 << 1);
    pub const CALL: Self = Self(1 << 2);
    pub const BET: Self = Self(1 << 3);
    pub const RAISE: Self = Self(1 << 4);
    pub const BET_OR_RAISE: Self = Self((1 << 3) | (1 << 4));
    pub const AGGR: Self = Self::BET_OR_RAISE;
    pub const AFQ_DENOM: Self = Self((1 << 0) | (1 << 2) | (1 << 3) | (1 << 4));
    pub const ANY: Self = Self(0x1F);

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn from_action(a: ActionKind) -> Self {
        match a {
            ActionKind::Fold => Self::FOLD,
            ActionKind::Check => Self::CHECK,
            ActionKind::Call => Self::CALL,
            ActionKind::Bet => Self::BET,
            ActionKind::Raise | ActionKind::AllIn => Self::RAISE,
            _ => Self(0),
        }
    }

    #[inline]
    pub const fn contains(self, a: ActionKind) -> bool {
        (self.0 & Self::from_action(a).0) != 0
    }
}

/// Helper bitmask over `Position` (`0..=9`).
#[inline]
pub const fn pos_bit(p: Position) -> u16 {
    1u16 << (p as u8)
}

pub const STEAL_POS_MASK: u16 = pos_bit(Position::Co) | pos_bit(Position::Btn) | pos_bit(Position::Sb);
pub const BLINDS_POS_MASK: u16 = pos_bit(Position::Sb) | pos_bit(Position::Bb);
pub const STRADDLE_POS_BIT: u16 = 1u16 << 10;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum HeroPrevMatch {
    Empty,
    Check,
    HasCheck,
    EmptyOrCheck,
    HasBetOrRaise,
    HasCall,
    NonEmpty,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum StreetLineMatch {
    Empty,
    SingleBet,       // "b"
    SingleCheck,     // "x"
    SingleCall,      // "c"
    CallOrCheckCall, // "c" or "xc"
    StartsWithCheck, // starts with "x"
    ContainsBet,
    ContainsRaise,
    ContainsCall,
    ContainsBetOrRaise,
    NoBetOrRaise,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum StreetRole {
    None,
    Me,
    Pfa,
    Other,
    AnyBettor,
}

// ============================================================================
// Unlimited-step Line Matching with exact `actor_seat` binding across streets!
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LineActor {
    Hero,
    AnyOpp,
    /// Bound opponent slot (`0..15`): binds to exact `actor_seat: u8` across steps and streets.
    OppVar(u8),
    Any,
    Pfa,
    NotPfa,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LineAction {
    Any,
    Check,
    Call,
    Bet,
    Raise,
    BetOrRaise,
    Fold,
}

impl LineAction {
    #[inline]
    pub const fn matches(self, action: ActionKind, street: Street) -> bool {
        match self {
            Self::Any => !matches!(action, ActionKind::Fold),
            Self::Check => matches!(action, ActionKind::Check),
            Self::Call => matches!(action, ActionKind::Call),
            Self::Bet => matches!(action, ActionKind::Bet),
            Self::Raise => {
                if matches!(street, Street::Preflop) {
                    matches!(action, ActionKind::Raise | ActionKind::Bet)
                } else {
                    matches!(action, ActionKind::Raise)
                }
            }
            Self::BetOrRaise => matches!(action, ActionKind::Bet | ActionKind::Raise),
            Self::Fold => matches!(action, ActionKind::Fold),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineStep {
    #[serde(default)]
    pub street: Option<Street>,
    pub actor: LineActor,
    pub action: LineAction,
    #[serde(default)]
    pub first_for_actor: bool,
    #[serde(default)]
    pub last_for_actor: bool,
    #[serde(default)]
    pub first_on_street: bool,
    #[serde(default)]
    pub last_nonfold_on_street: bool,
    #[serde(default)]
    pub first_raise_on_street: bool,
    #[serde(default)]
    pub is_limp: bool,
    #[serde(default)]
    pub is_not_limp: bool,
    #[serde(default)]
    pub is_ip_all: bool,
    #[serde(default)]
    pub is_oop_all: bool,
    #[serde(default)]
    pub is_ip_vpiped: bool,
    #[serde(default)]
    pub is_oop_vpiped: bool,
    #[serde(default)]
    pub allin: Option<bool>,
    #[serde(default)]
    pub full_raise: Option<bool>,
    #[serde(default)]
    pub posted_straddle: Option<bool>,
    #[serde(default)]
    pub position: Option<Position>,
    #[serde(default)]
    pub position_mask: Option<u16>,
    #[serde(default)]
    pub min_size_bp: Option<i64>,
    #[serde(default)]
    pub max_size_bp: Option<i64>,
    #[serde(default)]
    pub min_size_init_pot_bp: Option<i64>,
    #[serde(default)]
    pub max_size_init_pot_bp: Option<i64>,
    #[serde(default)]
    pub min_size_prev_bp: Option<i64>,
    #[serde(default)]
    pub max_size_prev_bp: Option<i64>,
    #[serde(default)]
    pub min_amount_bb_x100: Option<i32>,
    #[serde(default)]
    pub max_amount_bb_x100: Option<i32>,
    #[serde(default)]
    pub min_own_stack_bb_x100: Option<i32>,
    #[serde(default)]
    pub max_own_stack_bb_x100: Option<i32>,
    #[serde(default)]
    pub min_eff_stack_bb_x100: Option<i32>,
    #[serde(default)]
    pub max_eff_stack_bb_x100: Option<i32>,
    #[serde(default)]
    pub min_bet_to_eff_bp: Option<i64>,
    #[serde(default)]
    pub max_bet_to_eff_bp: Option<i64>,
}

impl LineStep {
    pub fn simple(actor: LineActor, action: LineAction) -> Self {
        Self {
            street: None,
            actor,
            action,
            first_for_actor: false,
            last_for_actor: false,
            first_on_street: false,
            last_nonfold_on_street: false,
            first_raise_on_street: false,
            is_limp: false,
            is_not_limp: false,
            is_ip_all: false,
            is_oop_all: false,
            is_ip_vpiped: false,
            is_oop_vpiped: false,
            allin: None,
            full_raise: None,
            posted_straddle: None,
            position: None,
            position_mask: None,
            min_size_bp: None,
            max_size_bp: None,
            min_size_init_pot_bp: None,
            max_size_init_pot_bp: None,
            min_size_prev_bp: None,
            max_size_prev_bp: None,
            min_amount_bb_x100: None,
            max_amount_bb_x100: None,
            min_own_stack_bb_x100: None,
            max_own_stack_bb_x100: None,
            min_eff_stack_bb_x100: None,
            max_eff_stack_bb_x100: None,
            min_bet_to_eff_bp: None,
            max_bet_to_eff_bp: None,
        }
    }

    #[inline]
    pub fn needs_numeric_details(&self) -> bool {
        self.min_size_bp.is_some()
            || self.max_size_bp.is_some()
            || self.min_size_init_pot_bp.is_some()
            || self.max_size_init_pot_bp.is_some()
            || self.min_size_prev_bp.is_some()
            || self.max_size_prev_bp.is_some()
            || self.min_amount_bb_x100.is_some()
            || self.max_amount_bb_x100.is_some()
            || self.min_own_stack_bb_x100.is_some()
            || self.max_own_stack_bb_x100.is_some()
            || self.min_eff_stack_bb_x100.is_some()
            || self.max_eff_stack_bb_x100.is_some()
            || self.min_bet_to_eff_bp.is_some()
            || self.max_bet_to_eff_bp.is_some()
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LineAnchor {
    /// Last `steps.len()` non-fold actions on the street (exact parity with `hh888::line`).
    Suffix,
    /// Exact full non-fold sequence on the street.
    Exact,
    /// First `steps.len()` non-fold actions on the street.
    Prefix,
    /// Any contiguous subsequence.
    Contains,
    /// Per-street contiguous non-fold sequence (supports explicit `LineAction::Fold` steps; resets contiguity across street boundaries).
    Contiguous,
    /// Per-street contiguous cross-street sequence whose final street's steps are suffix-anchored right before the scoring decision.
    CrossStreetContiguousSuffix,
    /// Non-contiguous subsequence (works for single-street or unlimited cross-street lines!).
    Subsequence,
    /// Prefix matching `steps` followed by zero or more opponent calls (`Hr( [0-9]c!?)*`).
    ExactThenOppCalls,
    /// Completed street / cross-street sequence pinning `steps[hero_step_idx]` strictly to Hero's current decision token,
    /// requiring contiguous prefix before Hero and contiguous suffix after Hero on the same street.
    DecisionFullLine { hero_step_idx: u8 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinePattern {
    /// `None` = match the decision's current street; `Some(st)` = match completed street `st` (e.g. `Preflop`, `Flop`).
    #[serde(default)]
    pub street: Option<Street>,
    /// When `true`, matches the concatenated non-fold token stream across all streets up to the current decision
    /// with full cross-street `actor_seat` binding (unlimited steps!).
    #[serde(default)]
    pub cross_street: bool,
    pub anchor: LineAnchor,
    pub steps: Vec<LineStep>,
}

impl LinePattern {
    /// Parse compact `hh888` line DSL, e.g. `"O1.r[f] H.r[f] O1.r"` or `"O.r[fn] O.c[fn]"`
    /// or cross-street `"pre:O1.r H.c flop:H.x O1.b H.c turn:H.x O1.b"`.
    pub fn parse_dsl(spec: &str, street: Option<Street>, anchor: LineAnchor) -> Result<Self> {
        let mut steps = Vec::new();
        let mut cross_street = false;
        let mut active_street: Option<Street> = None;

        for raw_tok in spec.split_whitespace() {
            if matches!(raw_tok, "->" | "→") {
                continue;
            }
            let mut tok = raw_tok;
            if let Some((st_str, rest)) = raw_tok.split_once(':') {
                let st = match st_str.to_ascii_lowercase().as_str() {
                    "pre" | "preflop" => Street::Preflop,
                    "flop" => Street::Flop,
                    "turn" => Street::Turn,
                    "river" => Street::River,
                    other => {
                        return Err(StatsError::ParseError(format!(
                            "unknown street prefix '{other}' in line DSL '{spec}'"
                        )));
                    }
                };
                cross_street = true;
                active_street = Some(st);
                tok = rest;
                if tok.is_empty() {
                    continue;
                }
            }

            let (who_str, act_part) = tok.split_once('.').ok_or_else(|| {
                StatsError::ParseError(format!("expected '<actor>.<action>' in '{tok}'"))
            })?;
            let actor = match who_str {
                "H" | "h" => LineActor::Hero,
                "O" | "o" => LineActor::AnyOpp,
                "*" | "ANY" | "any" => LineActor::Any,
                "PFA" | "pfa" => LineActor::Pfa,
                "!PFA" | "!pfa" => LineActor::NotPfa,
                s if (s.starts_with('O') || s.starts_with('o')) && s.len() >= 2 => {
                    let n: u8 = s[1..].parse().map_err(|_| {
                        StatsError::ParseError(format!("invalid opponent variable '{s}'"))
                    })?;
                    if n == 0 || n > 16 {
                        return Err(StatsError::ParseError(format!(
                            "opponent variable index out of 1..=16 in '{s}'"
                        )));
                    }
                    LineActor::OppVar(n - 1)
                }
                other => {
                    return Err(StatsError::ParseError(format!(
                        "unknown line actor '{other}' in '{spec}'"
                    )));
                }
            };

            let (act_ch, flags_str) = if let Some(b_idx) = act_part.find('[') {
                if !act_part.ends_with(']') {
                    return Err(StatsError::ParseError(format!(
                        "unclosed '[' in line token '{tok}'"
                    )));
                }
                (&act_part[..b_idx], &act_part[b_idx + 1..act_part.len() - 1])
            } else {
                (act_part, "")
            };

            let (action, implicit_allin) = match act_ch {
                "r" => (LineAction::Raise, None),
                "b" => (LineAction::Bet, None),
                "a" => (LineAction::BetOrRaise, None),
                "allin" | "ai" => (LineAction::BetOrRaise, Some(true)),
                "c" => (LineAction::Call, None),
                "x" => (LineAction::Check, None),
                "f" => (LineAction::Fold, None),
                "*" => (LineAction::Any, None),
                other => {
                    return Err(StatsError::ParseError(format!(
                        "unknown line action '{other}' in '{tok}'"
                    )));
                }
            };

            let mut step = LineStep::simple(actor, action);
            step.allin = implicit_allin;
            step.street = active_street;
            for ch in flags_str.chars() {
                match ch {
                    'f' => step.first_for_actor = true,
                    'F' => step.first_on_street = true,
                    'R' => step.first_raise_on_street = true,
                    'L' => step.is_limp = true,
                    'n' => step.allin = Some(false),
                    '!' => step.allin = Some(true),
                    _ => {
                        return Err(StatsError::ParseError(format!(
                            "unknown line flag '{ch}' in '{tok}'"
                        )));
                    }
                }
            }
            steps.push(step);
        }

        Ok(Self {
            street,
            cross_street,
            anchor,
            steps,
        })
    }
}

/// Compact `Copy` non-fold token produced during zero-allocation hand replay.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct LineToken {
    pub actor_seat: u8,
    pub street: u8,
    pub action: u8,
    pub seat_nth: u8,
    pub flags: u16,
    pub size_to_pot_bp: i32,
    pub size_to_init_pot_f32: f32,
    pub size_to_prev_bp: i32,
    pub amount_bb_x100: i32,
    pub own_stack_bb_x100: i32,
    pub eff_stack_bb_x100: i32,
    pub bet_to_eff_bp: i32,
}

const TOK_FIRST_FOR_ACTOR: u16 = 1 << 0;
const TOK_FIRST_ON_STREET: u16 = 1 << 1;
const TOK_PRIOR_RAISE: u16 = 1 << 2;
const TOK_STRICT_ALLIN: u16 = 1 << 3;
const TOK_H2N_ALLIN: u16 = 1 << 4;
const TOK_EFF_ALLIN: u16 = 1 << 5;
const TOK_FULL_RAISE: u16 = 1 << 6;
const TOK_LAST_FOR_ACTOR: u16 = 1 << 7;
const TOK_LAST_NONFOLD_ON_STREET: u16 = 1 << 8;
const TOK_IS_IP_ALL: u16 = 1 << 9;
const TOK_IS_OOP_ALL: u16 = 1 << 10;
const TOK_IS_FOLD: u16 = 1 << 11;
const TOK_IS_IP_VPIPED: u16 = 1 << 12;
const TOK_IS_OOP_VPIPED: u16 = 1 << 13;
const TOK_POSTED_STRADDLE: u16 = 1 << 14;

#[inline]
fn finalize_street_tokens(
    st_toks: &mut [LineToken],
    all_toks: &mut [LineToken],
    all_start: usize,
    seat_nth: &[u8; 16],
) {
    if let Some(last_nf) = st_toks.iter_mut().rev().find(|t| (t.flags & TOK_IS_FOLD) == 0) {
        last_nf.flags |= TOK_LAST_NONFOLD_ON_STREET;
    }
    for tok in st_toks.iter_mut() {
        let s = (tok.actor_seat as usize) & 15;
        if tok.seat_nth.saturating_add(1) == seat_nth[s] {
            tok.flags |= TOK_LAST_FOR_ACTOR;
        }
    }
    if all_start < all_toks.len() {
        let slice = &mut all_toks[all_start..];
        if let Some(last_nf) = slice.iter_mut().rev().find(|t| (t.flags & TOK_IS_FOLD) == 0) {
            last_nf.flags |= TOK_LAST_NONFOLD_ON_STREET;
        }
        for tok in slice.iter_mut() {
            let s = (tok.actor_seat as usize) & 15;
            if tok.seat_nth.saturating_add(1) == seat_nth[s] {
                tok.flags |= TOK_LAST_FOR_ACTOR;
            }
        }
    }
}

impl LineToken {
    #[inline]
    fn is_allin(self, mode: AllInMode) -> bool {
        match mode {
            AllInMode::Strict => (self.flags & (TOK_EFF_ALLIN | TOK_STRICT_ALLIN)) != 0,
            AllInMode::H2n15Bb => {
                (self.flags & (TOK_H2N_ALLIN | TOK_EFF_ALLIN | TOK_STRICT_ALLIN)) != 0
            }
        }
    }
}

#[inline]
fn step_matches_token(
    step: &LineStep,
    tok: LineToken,
    hero_seat: u8,
    pfa_seat: u8,
    allin_mode: AllInMode,
    seat_positions: &[u8; 16],
    bindings: &mut [u8; 16],
) -> bool {
    let st = Street::from_u8(tok.street);
    if let Some(req_st) = step.street {
        if req_st != st {
            return false;
        }
    }
    let act = ActionKind::from_u8(tok.action);
    if !step.action.matches(act, st) {
        return false;
    }
    match step.actor {
        LineActor::Hero => {
            if tok.actor_seat != hero_seat {
                return false;
            }
        }
        LineActor::AnyOpp => {
            if tok.actor_seat == hero_seat {
                return false;
            }
        }
        LineActor::OppVar(slot) => {
            if tok.actor_seat == hero_seat {
                return false;
            }
            let s = (slot as usize) & 15;
            if bindings[s] == 0xFF {
                if bindings.contains(&tok.actor_seat) {
                    return false;
                }
                bindings[s] = tok.actor_seat;
            } else if bindings[s] != tok.actor_seat {
                return false;
            }
        }
        LineActor::Any => {}
        LineActor::Pfa => {
            if tok.actor_seat != pfa_seat {
                return false;
            }
        }
        LineActor::NotPfa => {
            if tok.actor_seat == pfa_seat {
                return false;
            }
        }
    }

    if step.first_for_actor && (tok.flags & TOK_FIRST_FOR_ACTOR) == 0 {
        return false;
    }
    if step.last_for_actor && (tok.flags & TOK_LAST_FOR_ACTOR) == 0 {
        return false;
    }
    if step.first_on_street && (tok.flags & TOK_FIRST_ON_STREET) == 0 {
        return false;
    }
    if step.last_nonfold_on_street && (tok.flags & TOK_LAST_NONFOLD_ON_STREET) == 0 {
        return false;
    }
    if step.first_raise_on_street && (tok.flags & TOK_PRIOR_RAISE) != 0 {
        return false;
    }
    if step.is_limp && ((tok.flags & TOK_PRIOR_RAISE) != 0 || act != ActionKind::Call) {
        return false;
    }
    if step.is_not_limp && act == ActionKind::Call && (tok.flags & TOK_PRIOR_RAISE) == 0 {
        return false;
    }
    if step.is_ip_all && (tok.flags & TOK_IS_IP_ALL) == 0 {
        return false;
    }
    if step.is_oop_all && (tok.flags & TOK_IS_OOP_ALL) == 0 {
        return false;
    }
    if step.is_ip_vpiped && (tok.flags & TOK_IS_IP_VPIPED) == 0 {
        return false;
    }
    if step.is_oop_vpiped && (tok.flags & TOK_IS_OOP_VPIPED) == 0 {
        return false;
    }
    if let Some(req_ai) = step.allin {
        if tok.is_allin(allin_mode) != req_ai {
            return false;
        }
    }
    if let Some(req_full) = step.full_raise {
        if ((tok.flags & TOK_FULL_RAISE) != 0) != req_full {
            return false;
        }
    }
    if let Some(req_pos) = step.position {
        let sp = seat_positions[(tok.actor_seat as usize) & 15];
        if sp != req_pos as u8 {
            return false;
        }
    }
    if let Some(req_mask) = step.position_mask {
        let sp = seat_positions[(tok.actor_seat as usize) & 15];
        let pos_ok = (req_mask & (1u16 << (sp & 15))) != 0;
        let straddle_ok =
            (tok.flags & TOK_POSTED_STRADDLE) != 0 && (req_mask & STRADDLE_POS_BIT) != 0;
        if !pos_ok && !straddle_ok {
            return false;
        }
    }
    if let Some(req_straddle) = step.posted_straddle {
        if ((tok.flags & TOK_POSTED_STRADDLE) != 0) != req_straddle {
            return false;
        }
    }
    if let Some(min_bp) = step.min_size_bp {
        if (tok.size_to_pot_bp as i64) < min_bp {
            return false;
        }
    }
    if let Some(max_bp) = step.max_size_bp {
        if (tok.size_to_pot_bp as i64) >= max_bp {
            return false;
        }
    }
    if let Some(min_bp) = step.min_size_init_pot_bp {
        if ((tok.size_to_init_pot_f32 as f64) * 10_000.0) < (min_bp as f64) - 1e-3 {
            return false;
        }
    }
    if let Some(max_bp) = step.max_size_init_pot_bp {
        if ((tok.size_to_init_pot_f32 as f64) * 10_000.0) > (max_bp as f64) + 1e-3 {
            return false;
        }
    }
    if let Some(min_bp) = step.min_size_prev_bp {
        if (tok.size_to_prev_bp as i64) < min_bp {
            return false;
        }
    }
    if let Some(max_bp) = step.max_size_prev_bp {
        if (tok.size_to_prev_bp as i64) > max_bp {
            return false;
        }
    }
    if let Some(lo) = step.min_amount_bb_x100 {
        if tok.amount_bb_x100 < lo {
            return false;
        }
    }
    if let Some(hi) = step.max_amount_bb_x100 {
        if tok.amount_bb_x100 > hi {
            return false;
        }
    }
    if let Some(lo) = step.min_own_stack_bb_x100 {
        if tok.own_stack_bb_x100 < lo {
            return false;
        }
    }
    if let Some(hi) = step.max_own_stack_bb_x100 {
        if tok.own_stack_bb_x100 > hi {
            return false;
        }
    }
    if let Some(lo) = step.min_eff_stack_bb_x100 {
        if tok.eff_stack_bb_x100 < lo {
            return false;
        }
    }
    if let Some(hi) = step.max_eff_stack_bb_x100 {
        if tok.eff_stack_bb_x100 > hi {
            return false;
        }
    }
    if let Some(lo) = step.min_bet_to_eff_bp {
        if (tok.bet_to_eff_bp as i64) < lo {
            return false;
        }
    }
    if let Some(hi) = step.max_bet_to_eff_bp {
        if (tok.bet_to_eff_bp as i64) > hi {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn eval_contiguous_rec(
    want: &[LineStep],
    wi: usize,
    tokens: &[LineToken],
    ti: usize,
    prev_street: Option<u8>,
    require_no_leading_nonfold: bool,
    require_no_trailing_nonfold: bool,
    require_trailing_opp_calls: bool,
    cross_street: bool,
    anchor_step_tok: Option<(usize, usize)>,
    hero_seat: u8,
    pfa_seat: u8,
    allin_mode: AllInMode,
    seat_positions: &[u8; 16],
    bindings: [u8; 16],
) -> bool {
    if wi == want.len() {
        if require_no_trailing_nonfold {
            for &t in &tokens[ti..] {
                if (t.flags & TOK_IS_FOLD) == 0 {
                    return false;
                }
            }
        } else if require_trailing_opp_calls {
            for &t in &tokens[ti..] {
                if (t.flags & TOK_IS_FOLD) != 0 {
                    continue;
                }
                if t.actor_seat == hero_seat || ActionKind::from_u8(t.action) != ActionKind::Call {
                    return false;
                }
            }
        }
        return true;
    }
    let step = &want[wi];
    // Contiguity is enforced between consecutive steps on the SAME street (or at wi==0 when leading-anchored).
    // Across a street boundary in `cross_street`, scanning may freely skip earlier tokens to reach the new street.
    let same_street_contig = if wi == 0 {
        require_no_leading_nonfold
    } else if cross_street {
        match (prev_street, step.street) {
            (Some(ps), Some(ns)) => ps == (ns as u8),
            _ => true,
        }
    } else {
        true
    };

    if let Some((req_wi, req_ti)) = anchor_step_tok {
        if wi == req_wi {
            if req_ti < ti || req_ti >= tokens.len() {
                return false;
            }
            if same_street_contig
                && tokens[ti..req_ti]
                    .iter()
                    .any(|t| (t.flags & TOK_IS_FOLD) == 0)
            {
                return false;
            }
            let tok = tokens[req_ti];
            let mut next_b = bindings;
            return step_matches_token(
                step,
                tok,
                hero_seat,
                pfa_seat,
                allin_mode,
                seat_positions,
                &mut next_b,
            ) && eval_contiguous_rec(
                want,
                wi + 1,
                tokens,
                req_ti + 1,
                Some(tok.street),
                require_no_leading_nonfold,
                require_no_trailing_nonfold,
                require_trailing_opp_calls,
                cross_street,
                anchor_step_tok,
                hero_seat,
                pfa_seat,
                allin_mode,
                seat_positions,
                next_b,
            );
        }
    }

    let end_j = match anchor_step_tok {
        Some((req_wi, req_ti)) if wi < req_wi => req_ti.min(tokens.len()),
        _ => tokens.len(),
    };

    for j in ti..end_j {
        let tok = tokens[j];
        let is_fold = (tok.flags & TOK_IS_FOLD) != 0;
        let mut next_b = bindings;
        if step_matches_token(
            step,
            tok,
            hero_seat,
            pfa_seat,
            allin_mode,
            seat_positions,
            &mut next_b,
        ) && eval_contiguous_rec(
            want,
            wi + 1,
            tokens,
            j + 1,
            Some(tok.street),
            require_no_leading_nonfold,
            require_no_trailing_nonfold,
            require_trailing_opp_calls,
            cross_street,
            anchor_step_tok,
            hero_seat,
            pfa_seat,
            allin_mode,
            seat_positions,
            next_b,
        ) {
            return true;
        }
        if same_street_contig && !is_fold {
            // Cannot jump over a non-fold action on the same street!
            break;
        }
    }
    false
}

fn eval_line_pattern(
    pat: &LinePattern,
    tokens: &[LineToken],
    hero_seat: u8,
    pfa_seat: u8,
    allin_mode: AllInMode,
    seat_positions: &[u8; 16],
) -> bool {
    eval_line_pattern_anchored(
        pat,
        tokens,
        None,
        hero_seat,
        pfa_seat,
        allin_mode,
        seat_positions,
    )
}

fn eval_line_pattern_anchored(
    pat: &LinePattern,
    tokens: &[LineToken],
    anchor_tok: Option<usize>,
    hero_seat: u8,
    pfa_seat: u8,
    allin_mode: AllInMode,
    seat_positions: &[u8; 16],
) -> bool {
    let want = &pat.steps;
    let has_folds_in_stream = tokens.iter().any(|t| (t.flags & TOK_IS_FOLD) != 0);
    if !has_folds_in_stream && !pat.cross_street {
        // Ultra-fast direct path when no fold tokens exist in stream and single-street!
        match pat.anchor {
            LineAnchor::Exact => {
                if tokens.len() != want.len() {
                    return false;
                }
                let mut bindings = [0xFFu8; 16];
                for (step, &tok) in want.iter().zip(tokens.iter()) {
                    if !step_matches_token(
                        step,
                        tok,
                        hero_seat,
                        pfa_seat,
                        allin_mode,
                        seat_positions,
                        &mut bindings,
                    ) {
                        return false;
                    }
                }
                return true;
            }
            LineAnchor::Suffix | LineAnchor::CrossStreetContiguousSuffix => {
                if tokens.len() < want.len() {
                    return false;
                }
                let start = tokens.len() - want.len();
                let mut bindings = [0xFFu8; 16];
                for (step, &tok) in want.iter().zip(tokens[start..].iter()) {
                    if !step_matches_token(
                        step,
                        tok,
                        hero_seat,
                        pfa_seat,
                        allin_mode,
                        seat_positions,
                        &mut bindings,
                    ) {
                        return false;
                    }
                }
                return true;
            }
            LineAnchor::Prefix => {
                if tokens.len() < want.len() {
                    return false;
                }
                let mut bindings = [0xFFu8; 16];
                for (step, &tok) in want.iter().zip(tokens[..want.len()].iter()) {
                    if !step_matches_token(
                        step,
                        tok,
                        hero_seat,
                        pfa_seat,
                        allin_mode,
                        seat_positions,
                        &mut bindings,
                    ) {
                        return false;
                    }
                }
                return true;
            }
            LineAnchor::ExactThenOppCalls => {
                if tokens.len() < want.len() {
                    return false;
                }
                let mut bindings = [0xFFu8; 16];
                for (step, &tok) in want.iter().zip(tokens[..want.len()].iter()) {
                    if !step_matches_token(
                        step,
                        tok,
                        hero_seat,
                        pfa_seat,
                        allin_mode,
                        seat_positions,
                        &mut bindings,
                    ) {
                        return false;
                    }
                }
                for &tok in &tokens[want.len()..] {
                    if tok.actor_seat == hero_seat
                        || ActionKind::from_u8(tok.action) != ActionKind::Call
                    {
                        return false;
                    }
                }
                return true;
            }
            LineAnchor::Contains | LineAnchor::Contiguous => {
                if want.is_empty() {
                    return true;
                }
                if tokens.len() < want.len() {
                    return false;
                }
                for start in 0..=(tokens.len() - want.len()) {
                    let mut bindings = [0xFFu8; 16];
                    let mut ok = true;
                    for (step, &tok) in want.iter().zip(tokens[start..start + want.len()].iter()) {
                        if !step_matches_token(
                            step,
                            tok,
                            hero_seat,
                            pfa_seat,
                            allin_mode,
                            seat_positions,
                            &mut bindings,
                        ) {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        return true;
                    }
                }
                return false;
            }
            LineAnchor::Subsequence | LineAnchor::DecisionFullLine { .. } => {}
        }
    } else if has_folds_in_stream
        && !pat.cross_street
        && !matches!(
            pat.anchor,
            LineAnchor::DecisionFullLine { .. }
                | LineAnchor::Subsequence
                | LineAnchor::Contains
                | LineAnchor::Contiguous
        )
        && !want.iter().any(|s| s.action == LineAction::Fold)
    {
        // Zero-recursion fold-skipping fast path when a popup also contains Fold-step stats.
        match pat.anchor {
            LineAnchor::Exact => {
                let mut wi = 0usize;
                let mut bindings = [0xFFu8; 16];
                for &tok in tokens {
                    if (tok.flags & TOK_IS_FOLD) != 0 {
                        continue;
                    }
                    if wi >= want.len()
                        || !step_matches_token(
                            &want[wi],
                            tok,
                            hero_seat,
                            pfa_seat,
                            allin_mode,
                            seat_positions,
                            &mut bindings,
                        )
                    {
                        return false;
                    }
                    wi += 1;
                }
                return wi == want.len();
            }
            LineAnchor::Prefix => {
                if want.is_empty() {
                    return true;
                }
                let mut wi = 0usize;
                let mut bindings = [0xFFu8; 16];
                for &tok in tokens {
                    if (tok.flags & TOK_IS_FOLD) != 0 {
                        continue;
                    }
                    if !step_matches_token(
                        &want[wi],
                        tok,
                        hero_seat,
                        pfa_seat,
                        allin_mode,
                        seat_positions,
                        &mut bindings,
                    ) {
                        return false;
                    }
                    wi += 1;
                    if wi == want.len() {
                        return true;
                    }
                }
                return false;
            }
            LineAnchor::ExactThenOppCalls => {
                let mut wi = 0usize;
                let mut bindings = [0xFFu8; 16];
                for &tok in tokens {
                    if (tok.flags & TOK_IS_FOLD) != 0 {
                        continue;
                    }
                    if wi < want.len() {
                        if !step_matches_token(
                            &want[wi],
                            tok,
                            hero_seat,
                            pfa_seat,
                            allin_mode,
                            seat_positions,
                            &mut bindings,
                        ) {
                            return false;
                        }
                        wi += 1;
                    } else if tok.actor_seat == hero_seat
                        || ActionKind::from_u8(tok.action) != ActionKind::Call
                    {
                        return false;
                    }
                }
                return wi == want.len();
            }
            LineAnchor::Suffix | LineAnchor::CrossStreetContiguousSuffix => {
                if want.is_empty() {
                    return true;
                }
                let mut wi = want.len();
                let mut bindings = [0xFFu8; 16];
                for &tok in tokens.iter().rev() {
                    if (tok.flags & TOK_IS_FOLD) != 0 {
                        continue;
                    }
                    wi -= 1;
                    if !step_matches_token(
                        &want[wi],
                        tok,
                        hero_seat,
                        pfa_seat,
                        allin_mode,
                        seat_positions,
                        &mut bindings,
                    ) {
                        return false;
                    }
                    if wi == 0 {
                        return true;
                    }
                }
                return false;
            }
            LineAnchor::Contains
            | LineAnchor::Contiguous
            | LineAnchor::Subsequence
            | LineAnchor::DecisionFullLine { .. } => {}
        }
    }

    match pat.anchor {
        LineAnchor::Exact => eval_contiguous_rec(
            want,
            0,
            tokens,
            0,
            None,
            true,
            true,
            false,
            pat.cross_street,
            None,
            hero_seat,
            pfa_seat,
            allin_mode,
            seat_positions,
            [0xFFu8; 16],
        ),
        LineAnchor::Suffix | LineAnchor::CrossStreetContiguousSuffix => eval_contiguous_rec(
            want,
            0,
            tokens,
            0,
            None,
            false,
            true,
            false,
            pat.cross_street,
            None,
            hero_seat,
            pfa_seat,
            allin_mode,
            seat_positions,
            [0xFFu8; 16],
        ),
        LineAnchor::Prefix => eval_contiguous_rec(
            want,
            0,
            tokens,
            0,
            None,
            true,
            false,
            false,
            pat.cross_street,
            None,
            hero_seat,
            pfa_seat,
            allin_mode,
            seat_positions,
            [0xFFu8; 16],
        ),
        LineAnchor::ExactThenOppCalls => eval_contiguous_rec(
            want,
            0,
            tokens,
            0,
            None,
            true,
            false,
            true,
            pat.cross_street,
            None,
            hero_seat,
            pfa_seat,
            allin_mode,
            seat_positions,
            [0xFFu8; 16],
        ),
        LineAnchor::DecisionFullLine { hero_step_idx } => {
            let Some(req_ti) = anchor_tok else {
                return false;
            };
            let req_wi = hero_step_idx as usize;
            if req_wi >= want.len() || req_ti >= tokens.len() {
                return false;
            }
            eval_contiguous_rec(
                want,
                0,
                tokens,
                0,
                None,
                false,
                false,
                false,
                pat.cross_street,
                Some((req_wi, req_ti)),
                hero_seat,
                pfa_seat,
                allin_mode,
                seat_positions,
                [0xFFu8; 16],
            )
        }
        LineAnchor::Contains | LineAnchor::Contiguous => {
            if want.is_empty() {
                return true;
            }
            eval_contiguous_rec(
                want,
                0,
                tokens,
                0,
                None,
                false,
                false,
                false,
                pat.cross_street,
                None,
                hero_seat,
                pfa_seat,
                allin_mode,
                seat_positions,
                [0xFFu8; 16],
            )
        }
        LineAnchor::Subsequence => {
            if want.is_empty() {
                return true;
            }
            fn rec(
                want: &[LineStep],
                wi: usize,
                tokens: &[LineToken],
                ti: usize,
                hero_seat: u8,
                pfa_seat: u8,
                allin_mode: AllInMode,
                seat_positions: &[u8; 16],
                bindings: [u8; 16],
            ) -> bool {
                if wi == want.len() {
                    return true;
                }
                let rem_need = want.len() - wi;
                if ti + rem_need > tokens.len() {
                    return false;
                }
                let step = &want[wi];
                for j in ti..=(tokens.len() - rem_need) {
                    let mut next_b = bindings;
                    if step_matches_token(
                        step,
                        tokens[j],
                        hero_seat,
                        pfa_seat,
                        allin_mode,
                        seat_positions,
                        &mut next_b,
                    ) && rec(
                        want,
                        wi + 1,
                        tokens,
                        j + 1,
                        hero_seat,
                        pfa_seat,
                        allin_mode,
                        seat_positions,
                        next_b,
                    ) {
                        return true;
                    }
                }
                false
            }
            rec(
                want,
                0,
                tokens,
                0,
                hero_seat,
                pfa_seat,
                allin_mode,
                seat_positions,
                [0xFFu8; 16],
            )
        }
    }
}

// ============================================================================
// Field-vs-Field Arithmetic Expressions & Predicate Bytecode VM
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum NumericField {
    /// Constant `1.0` representing 1 big blind (`bb` in `2*open - bb <= 0.5*eff_stack`).
    OneBb,
    BbUnits,
    SbBb,
    AnteBb,
    StraddleBb,
    StartingStackBb,
    StartingEffStackBb,
    OwnStackBb,
    EffStackAtDecisionBb,
    EffStackVpipedBb,
    PairwiseEffStackBb,
    OwnTotalStreetStackBb,
    EffTotalStreetStackBb,
    EffTotalStreetVpipedBb,
    RemainingAfterActionBb,
    PotBeforeBb,
    StreetInitialPotBb,
    FlopInitialPotBb,
    TurnInitialPotBb,
    RiverInitialPotBb,
    ToCallBb,
    CallAmountBb,
    CallSizeToPotBp,
    CallSizeToInitialPotBp,
    AmountBb,
    EffectiveAmountBb,
    TotalStreetBetBb,
    EffectiveTotalStreetBetBb,
    PrevBetIncrementBb,
    OpenToBb,
    MinRaiseToBb,
    MinRaiseAddBb,
    Spr,
    StreetInitialSpr,
    SizeToPotBp,
    SizeToPotPct,
    SizeToInitialPotBp,
    SizeToPrevActionBp,
    SizePlPotPctBp,
    RaiseMultipleX,
    AggrSizeToPotBp,
    FacingBetBb,
    HeroInvestedBeforeBb,
    NetBb,
    EvNetBb,
    EvFromNodeBb,
    NetCurrency,
    EvNetCurrency,
    ActionNumOnStreet,
    NBets,
    NCallers,
    NChecked,
    NShortAllins,
    NLimpers,
    PreflopRaises,
    HeroPreflopRaiseLevel,
    NPlayers,
    TableMax,
    NStreet,
    NStreetActive,
    NActiveWithChips,
    NLeft,
    NFlop,
    NFlopActive,
    NTurn,
    NTurnActive,
    NRiver,
    NRiverActive,
    NbFlop,
    NbTurn,
    NbRiver,
    StreetIdx,
    TimeMs,
    HandClassCode,
    PostflopCategoryCode,
    Combo169,
    BuyinCents,
    BountyUnits,
    FacingSizeToPotBp,
    FacingSizeToInitialPotBp,
    FacingSizeToPrevActionBp,
    FacingEffectiveBetBb,
}

impl NumericField {
    pub fn parse_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "bb" | "one_bb" => Some(Self::OneBb),
            "bb_units" | "bb_size" => Some(Self::BbUnits),
            "sb_bb" => Some(Self::SbBb),
            "ante_bb" => Some(Self::AnteBb),
            "straddle_bb" => Some(Self::StraddleBb),
            "starting_stack" | "starting_stack_bb" | "stack_bb" => Some(Self::StartingStackBb),
            "eff_start_bb" | "starting_eff_stack" | "starting_eff_stack_bb" => {
                Some(Self::StartingEffStackBb)
            }
            "own_stack" | "own_stack_bb" | "behind_bb" => Some(Self::OwnStackBb),
            "eff_stack" | "eff_stack_bb" | "eff_stack_at_decision" | "eff_stack_at_decision_bb" => {
                Some(Self::EffStackAtDecisionBb)
            }
            "eff_stack_vpiped" | "eff_stack_vpiped_bb" => Some(Self::EffStackVpipedBb),
            "pairwise_stack" | "pairwise_eff_stack" | "pairwise_eff_stack_bb" => {
                Some(Self::PairwiseEffStackBb)
            }
            "own_total_bb" => Some(Self::OwnTotalStreetStackBb),
            "eff_total_bb" | "eff_bb" => Some(Self::EffTotalStreetStackBb),
            "eff_total_vpiped_bb" => Some(Self::EffTotalStreetVpipedBb),
            "remaining_after_bb" | "rem_bb" => Some(Self::RemainingAfterActionBb),
            "pot" | "pot_bb" | "pot_before_bb" => Some(Self::PotBeforeBb),
            "initial_pot" | "street_initial_pot_bb" => Some(Self::StreetInitialPotBb),
            "flop_initial_pot_bb" => Some(Self::FlopInitialPotBb),
            "turn_initial_pot_bb" => Some(Self::TurnInitialPotBb),
            "river_initial_pot_bb" => Some(Self::RiverInitialPotBb),
            "to_call" | "to_call_bb" => Some(Self::ToCallBb),
            "call_amount" | "call_amount_bb" => Some(Self::CallAmountBb),
            "call_size_to_pot_bp" => Some(Self::CallSizeToPotBp),
            "call_size_to_initial_pot_bp" => Some(Self::CallSizeToInitialPotBp),
            "amount" | "amount_bb" | "add_bb" => Some(Self::AmountBb),
            "effective_amount" | "effective_amount_bb" | "eff_bet_bb" => {
                Some(Self::EffectiveAmountBb)
            }
            "total_street_bet" | "to_bb" => Some(Self::TotalStreetBetBb),
            "effective_total_street_bet" | "eff_to_bb" => Some(Self::EffectiveTotalStreetBetBb),
            "prev_bet_increment" | "prev_bet_increment_bb" => Some(Self::PrevBetIncrementBb),
            "open" | "open_to_bb" | "open_size_bb" => Some(Self::OpenToBb),
            "min_raise_to" | "min_raise_to_bb" => Some(Self::MinRaiseToBb),
            "min_raise_add" | "min_raise_add_bb" => Some(Self::MinRaiseAddBb),
            "spr" => Some(Self::Spr),
            "initial_spr" | "street_initial_spr" => Some(Self::StreetInitialSpr),
            "size_to_pot_bp" | "pot_bp" => Some(Self::SizeToPotBp),
            "size_to_pot_pct" | "pot_pct" => Some(Self::SizeToPotPct),
            "size_to_initial_pot_bp" => Some(Self::SizeToInitialPotBp),
            "size_to_prev_action_bp" => Some(Self::SizeToPrevActionBp),
            "size_pl_pot_pct_bp" | "pl_pot_pct_bp" => Some(Self::SizePlPotPctBp),
            "raise_x" | "raise_multiple" => Some(Self::RaiseMultipleX),
            "aggr_size_to_pot_bp" => Some(Self::AggrSizeToPotBp),
            "facing_bet" | "facing_bet_bb" => Some(Self::FacingBetBb),
            "invested_before_bb" => Some(Self::HeroInvestedBeforeBb),
            "net_bb" => Some(Self::NetBb),
            "ev_net_bb" => Some(Self::EvNetBb),
            "ev_from_node_bb" => Some(Self::EvFromNodeBb),
            "net_currency" => Some(Self::NetCurrency),
            "ev_net_currency" => Some(Self::EvNetCurrency),
            "nth" | "action_num" => Some(Self::ActionNumOnStreet),
            "n_bets" => Some(Self::NBets),
            "n_callers" => Some(Self::NCallers),
            "n_checked" => Some(Self::NChecked),
            "n_short" => Some(Self::NShortAllins),
            "n_limpers" => Some(Self::NLimpers),
            "pf_raises" => Some(Self::PreflopRaises),
            "p_raise_level" => Some(Self::HeroPreflopRaiseLevel),
            "n_players" | "n" => Some(Self::NPlayers),
            "table_max" => Some(Self::TableMax),
            "n_street" => Some(Self::NStreet),
            "n_street_active" => Some(Self::NStreetActive),
            "active_players" | "n_active" | "n_act" => Some(Self::NActiveWithChips),
            "n_left" => Some(Self::NLeft),
            "n_flop" => Some(Self::NFlop),
            "n_flop_active" => Some(Self::NFlopActive),
            "n_turn" => Some(Self::NTurn),
            "n_turn_active" => Some(Self::NTurnActive),
            "n_river" => Some(Self::NRiver),
            "n_river_active" => Some(Self::NRiverActive),
            "nb_flop" => Some(Self::NbFlop),
            "nb_turn" => Some(Self::NbTurn),
            "nb_river" => Some(Self::NbRiver),
            "street" | "street_idx" => Some(Self::StreetIdx),
            "time_ms" => Some(Self::TimeMs),
            "hand_class" => Some(Self::HandClassCode),
            "postflop_category" => Some(Self::PostflopCategoryCode),
            "combo_169" => Some(Self::Combo169),
            "buyin_cents" => Some(Self::BuyinCents),
            "bounty_units" => Some(Self::BountyUnits),
            "facing_size_to_pot_bp" => Some(Self::FacingSizeToPotBp),
            "facing_size_to_initial_pot_bp" => Some(Self::FacingSizeToInitialPotBp),
            "facing_size_to_prev_action_bp" => Some(Self::FacingSizeToPrevActionBp),
            "facing_effective_bet_bb" => Some(Self::FacingEffectiveBetBb),
            _ => None,
        }
    }
}

/// All canonical numeric field identifiers accepted by `Pred::cmp_expr` / `field_comparisons`.
pub const CANONICAL_NUMERIC_FIELDS: &[&str] = &[
    "bb",
    "bb_units",
    "sb_bb",
    "ante_bb",
    "straddle_bb",
    "starting_stack",
    "starting_eff_stack",
    "own_stack",
    "eff_stack",
    "eff_stack_vpiped",
    "pairwise_stack",
    "own_total_bb",
    "eff_total_bb",
    "eff_total_vpiped_bb",
    "remaining_after_bb",
    "pot_before_bb",
    "street_initial_pot_bb",
    "flop_initial_pot_bb",
    "turn_initial_pot_bb",
    "river_initial_pot_bb",
    "to_call_bb",
    "call_amount_bb",
    "call_size_to_pot_bp",
    "call_size_to_initial_pot_bp",
    "amount_bb",
    "effective_amount_bb",
    "total_street_bet",
    "effective_total_street_bet",
    "prev_bet_increment_bb",
    "open_to_bb",
    "min_raise_to_bb",
    "min_raise_add_bb",
    "spr",
    "street_initial_spr",
    "size_to_pot_bp",
    "size_to_pot_pct",
    "size_to_initial_pot_bp",
    "size_to_prev_action_bp",
    "size_pl_pot_pct_bp",
    "raise_x",
    "aggr_size_to_pot_bp",
    "facing_bet_bb",
    "invested_before_bb",
    "net_bb",
    "ev_net_bb",
    "ev_from_node_bb",
    "net_currency",
    "ev_net_currency",
    "nth",
    "n_bets",
    "n_callers",
    "n_checked",
    "n_short",
    "n_limpers",
    "pf_raises",
    "p_raise_level",
    "n_players",
    "table_max",
    "n_street",
    "n_street_active",
    "n_active",
    "n_left",
    "n_flop",
    "n_flop_active",
    "n_turn",
    "n_turn_active",
    "n_river",
    "n_river_active",
    "nb_flop",
    "nb_turn",
    "nb_river",
    "street",
    "time_ms",
    "hand_class",
    "postflop_category",
    "combo_169",
    "buyin_cents",
    "bounty_units",
    "facing_size_to_pot_bp",
    "facing_size_to_initial_pot_bp",
    "facing_size_to_prev_action_bp",
    "facing_effective_bet_bb",
];

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ArithExpr {
    Const(f64),
    Field(NumericField),
    Neg(Box<ArithExpr>),
    Abs(Box<ArithExpr>),
    Add(Box<ArithExpr>, Box<ArithExpr>),
    Sub(Box<ArithExpr>, Box<ArithExpr>),
    Mul(Box<ArithExpr>, Box<ArithExpr>),
    Div(Box<ArithExpr>, Box<ArithExpr>),
    Min(Box<ArithExpr>, Box<ArithExpr>),
    Max(Box<ArithExpr>, Box<ArithExpr>),
}

impl ArithExpr {
    pub fn parse(input: &str) -> Result<Self> {
        let mut p = ArithParser::new(input);
        let expr = p.parse_add_sub()?;
        p.skip_ws();
        if !p.is_eof() {
            return Err(StatsError::ParseError(format!(
                "unexpected trailing token '{}' in arithmetic expr '{input}'",
                p.rest()
            )));
        }
        Ok(expr)
    }

    /// Parse a field-vs-field comparison string such as `"2*open - bb <= 0.5*eff_stack"` or `"spr >= 3.0"`.
    pub fn parse_cmp(input: &str) -> Result<Pred> {
        let mut p = ArithParser::new(input);
        let lhs = p.parse_add_sub()?;
        p.skip_ws();
        let op = if p.eat("<=") {
            CmpOp::Le
        } else if p.eat(">=") {
            CmpOp::Ge
        } else if p.eat("==") {
            CmpOp::Eq
        } else if p.eat("!=") {
            CmpOp::Ne
        } else if p.eat("<") {
            CmpOp::Lt
        } else if p.eat(">") {
            CmpOp::Gt
        } else if p.eat("=") {
            CmpOp::Eq
        } else {
            return Err(StatsError::ParseError(format!(
                "expected comparison operator in '{input}' at '{}'",
                p.rest()
            )));
        };
        let rhs = p.parse_add_sub()?;
        p.skip_ws();
        if !p.is_eof() {
            return Err(StatsError::ParseError(format!(
                "unexpected trailing token '{}' in comparison '{input}'",
                p.rest()
            )));
        }
        Ok(Pred::ArithCmp { lhs, op, rhs })
    }
}

struct ArithParser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> ArithParser<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }
    fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }
    fn skip_ws(&mut self) {
        while let Some(b) = self.src.as_bytes().get(self.pos) {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }
    fn eat(&mut self, lit: &str) -> bool {
        self.skip_ws();
        if self.rest().starts_with(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }
    fn parse_add_sub(&mut self) -> Result<ArithExpr> {
        let mut lhs = self.parse_mul_div()?;
        loop {
            self.skip_ws();
            if self.eat("+") {
                let rhs = self.parse_mul_div()?;
                lhs = ArithExpr::Add(Box::new(lhs), Box::new(rhs));
            } else if self.eat("-") {
                let rhs = self.parse_mul_div()?;
                lhs = ArithExpr::Sub(Box::new(lhs), Box::new(rhs));
            } else {
                break;
            }
        }
        Ok(lhs)
    }
    fn parse_mul_div(&mut self) -> Result<ArithExpr> {
        let mut lhs = self.parse_unary()?;
        loop {
            self.skip_ws();
            if self.eat("*") {
                let rhs = self.parse_unary()?;
                lhs = ArithExpr::Mul(Box::new(lhs), Box::new(rhs));
            } else if self.eat("/") {
                let rhs = self.parse_unary()?;
                lhs = ArithExpr::Div(Box::new(lhs), Box::new(rhs));
            } else {
                break;
            }
        }
        Ok(lhs)
    }
    fn parse_unary(&mut self) -> Result<ArithExpr> {
        self.skip_ws();
        if self.eat("-") {
            return Ok(ArithExpr::Neg(Box::new(self.parse_unary()?)));
        }
        if self.eat("+") {
            return self.parse_unary();
        }
        self.parse_primary()
    }
    fn parse_primary(&mut self) -> Result<ArithExpr> {
        self.skip_ws();
        if self.eat("(") {
            let e = self.parse_add_sub()?;
            if !self.eat(")") {
                return Err(StatsError::ParseError("missing ')' in arithmetic expr".into()));
            }
            return Ok(e);
        }
        let start = self.pos;
        let bytes = self.src.as_bytes();
        if start < bytes.len() && (bytes[start].is_ascii_digit() || bytes[start] == b'.') {
            while self.pos < bytes.len()
                && (bytes[self.pos].is_ascii_digit() || bytes[self.pos] == b'.')
            {
                self.pos += 1;
            }
            let num: f64 = self.src[start..self.pos].parse().map_err(|_| {
                StatsError::ParseError(format!("invalid number '{}'", &self.src[start..self.pos]))
            })?;
            return Ok(ArithExpr::Const(num));
        }
        if start < bytes.len() && (bytes[start].is_ascii_alphabetic() || bytes[start] == b'_') {
            while self.pos < bytes.len()
                && (bytes[self.pos].is_ascii_alphanumeric() || bytes[self.pos] == b'_')
            {
                self.pos += 1;
            }
            let ident = &self.src[start..self.pos];
            self.skip_ws();
            if self.eat("(") {
                match ident.to_ascii_lowercase().as_str() {
                    "abs" => {
                        let a = self.parse_add_sub()?;
                        if !self.eat(")") {
                            return Err(StatsError::ParseError("expected ')' after abs(".into()));
                        }
                        return Ok(ArithExpr::Abs(Box::new(a)));
                    }
                    "min" => {
                        let a = self.parse_add_sub()?;
                        if !self.eat(",") {
                            return Err(StatsError::ParseError("expected ',' in min(a,b)".into()));
                        }
                        let b = self.parse_add_sub()?;
                        if !self.eat(")") {
                            return Err(StatsError::ParseError("expected ')' after min(".into()));
                        }
                        return Ok(ArithExpr::Min(Box::new(a), Box::new(b)));
                    }
                    "max" => {
                        let a = self.parse_add_sub()?;
                        if !self.eat(",") {
                            return Err(StatsError::ParseError("expected ',' in max(a,b)".into()));
                        }
                        let b = self.parse_add_sub()?;
                        if !self.eat(")") {
                            return Err(StatsError::ParseError("expected ')' after max(".into()));
                        }
                        return Ok(ArithExpr::Max(Box::new(a), Box::new(b)));
                    }
                    other => {
                        return Err(StatsError::ParseError(format!(
                            "unknown arithmetic function '{other}'"
                        )));
                    }
                }
            }
            let field = NumericField::parse_name(ident).ok_or_else(|| {
                StatsError::ParseError(format!("unknown numeric field '{ident}'"))
            })?;
            return Ok(ArithExpr::Field(field));
        }
        Err(StatsError::ParseError(format!(
            "unexpected token '{}' in arithmetic expr",
            self.rest()
        )))
    }
}

/// Declarative predicate AST compiled into flat bytecode instructions for the Stat VM.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Pred {
    True,
    False,
    And(Vec<Pred>),
    Or(Vec<Pred>),
    Not(Box<Pred>),
    ArithCmp {
        lhs: ArithExpr,
        op: CmpOp,
        rhs: ArithExpr,
    },
    ActionIs(ActionMask),
    StreetIs(Street),
    IsStrictAllIn,
    IsH2nAllIn,
    IsEffectiveAllIn,
    IsModeAllIn,
    IsFullRaise,
    IsIncompleteAllIn,
    RaiseAvail,
    NaiRaiseAvail,
    FullRaiseAvail,
    CallIsAllIn,
    FacingAllIn,
    FacingShortAllIn,
    HeroPosIn(u16),
    OpenerPosIn(u16),
    AggrPosIn(u16),
    OppPosIn(u16),
    IsIpAll,
    IsOopAll,
    IsIpVpiped,
    IsOopVpiped,
    IsRelMid,
    IsHuStreet,
    IsHuActive,
    IsHuTable,
    IsSbOnBtn,
    IsHeroByNickname,
    Walk,
    ActedPre,
    Vpip,
    Pfr,
    VpipH2n,
    SawFlop,
    ActedFlop,
    SawTurn,
    SawRiver,
    WentToSd,
    Wtsd,
    WonAnyPot,
    WonAtSd,
    LostAtSd,
    WonNetPositive,
    AllInHand,
    HasHoleCards,
    IsCash,
    IsTournament,
    IsPko,
    Unopened,
    OpenFirstIn,
    PotTypeIs(PotType),
    IsPfa,
    PfaIn,
    PfaBefore,
    PfaAllIn,
    AggrIsPfa,
    AggrIsAllIn,
    HeroActedBeforeOnStreet,
    HeroLastActionOnStreet,
    LastNonFoldActionOnStreet,
    NoRaiseBeforeOnStreet,
    IsFirstRaiseOnStreet,
    HeroPrevOnStreet(HeroPrevMatch),
    HeroStreetLine {
        street: Street,
        line: StreetLineMatch,
    },
    FirstBettorRole {
        street: Street,
        role: StreetRole,
    },
    LineMatch(LinePattern),
    BoardTextureAll(u32),
    BoardTextureAny(u32),
    BoardTextureNone(u32),
    PostflopCategoryIn(u8),
    HandClassIn(u16),
    /// 169-bit mask over canonical 13x13 NLH combos (`0..168`, bit `i` in `mask[i / 64] & (1 << (i % 64))`).
    Combo169In([u64; 3]),
    HasFlushDraw,
    HasOesd,
    HasGutshot,
    H2nFlopBoardMask(u64),
    H2nTurnBoardMask(u64),
    H2nRiverBoardMask(u64),
    H2nHandMask {
        street: Street,
        mask: u64,
    },
}

impl Pred {
    pub fn and(items: Vec<Pred>) -> Self {
        Self::And(items)
    }
    pub fn or(items: Vec<Pred>) -> Self {
        Self::Or(items)
    }
    pub fn not(p: Pred) -> Self {
        Self::Not(Box::new(p))
    }
    pub fn cmp_field(field: NumericField, op: CmpOp, value: f64) -> Self {
        Self::ArithCmp {
            lhs: ArithExpr::Field(field),
            op,
            rhs: ArithExpr::Const(value),
        }
    }
    pub fn cmp_expr(expr: &str) -> Result<Self> {
        ArithExpr::parse_cmp(expr)
    }
    pub fn line(spec: &str) -> Result<Self> {
        Ok(Self::LineMatch(LinePattern::parse_dsl(
            spec,
            None,
            LineAnchor::Suffix,
        )?))
    }
    pub fn line_on(street: Street, spec: &str, anchor: LineAnchor) -> Result<Self> {
        Ok(Self::LineMatch(LinePattern::parse_dsl(
            spec,
            Some(street),
            anchor,
        )?))
    }
}

// ============================================================================
// Flat Bytecode Representation (Zero heap pointer chasing per hand!)
// ============================================================================

#[inline]
fn arithmetic_ratio(numerator: f64, denominator: f64) -> f64 {
    if denominator == 0.0 {
        f64::NAN
    } else {
        numerator / denominator
    }
}

#[derive(Copy, Clone, Debug)]
enum ArithOp {
    PushConst(f64),
    PushField(NumericField),
    Neg,
    Abs,
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
}

#[derive(Copy, Clone, Debug)]
enum PredOp {
    PushBool(bool),
    Not,
    /// Short-circuit jump for `And`: if top of stack is false, leave false and jump to `target`.
    JumpIfFalseKeep(u16),
    /// Short-circuit jump for `Or`: if top of stack is true, leave true and jump to `target`.
    JumpIfTrueKeep(u16),
    /// Pop top of stack (used right after a non-taken short-circuit branch).
    Pop,
    EvalArithCmp {
        start: u16,
        lhs_len: u16,
        rhs_len: u16,
        op: CmpOp,
    },
    FieldCmpConst {
        field: NumericField,
        op: CmpOp,
        val_bits: u64,
    },
    ActionIs(ActionMask),
    StreetIs(Street),
    IsStrictAllIn,
    IsH2nAllIn,
    IsEffectiveAllIn,
    IsModeAllIn,
    IsFullRaise,
    IsIncompleteAllIn,
    RaiseAvail,
    NaiRaiseAvail,
    FullRaiseAvail,
    CallIsAllIn,
    FacingAllIn,
    FacingShortAllIn,
    HeroPosIn(u16),
    OpenerPosIn(u16),
    AggrPosIn(u16),
    OppPosIn(u16),
    IsIpAll,
    IsOopAll,
    IsIpVpiped,
    IsOopVpiped,
    IsRelMid,
    IsHuStreet,
    IsHuActive,
    IsHuTable,
    IsSbOnBtn,
    IsHeroByNickname,
    Walk,
    ActedPre,
    Vpip,
    Pfr,
    VpipH2n,
    SawFlop,
    ActedFlop,
    SawTurn,
    SawRiver,
    WentToSd,
    Wtsd,
    WonAnyPot,
    WonAtSd,
    LostAtSd,
    WonNetPositive,
    AllInHand,
    HasHoleCards,
    IsCash,
    IsTournament,
    IsPko,
    Unopened,
    OpenFirstIn,
    PotTypeIs(PotType),
    IsPfa,
    PfaIn,
    PfaBefore,
    PfaAllIn,
    AggrIsPfa,
    AggrIsAllIn,
    HeroActedBeforeOnStreet,
    HeroLastActionOnStreet,
    LastNonFoldActionOnStreet,
    NoRaiseBeforeOnStreet,
    IsFirstRaiseOnStreet,
    HeroPrevOnStreet(HeroPrevMatch),
    HeroStreetLine(Street, StreetLineMatch),
    FirstBettorRole(Street, StreetRole),
    LineMatch(u16),
    CachedLine(u16),
    BoardTextureAll(u32),
    BoardTextureAny(u32),
    BoardTextureNone(u32),
    PostflopCategoryIn(u8),
    HandClassIn(u16),
    Combo169In(u16),
    HasFlushDraw,
    HasOesd,
    HasGutshot,
    H2nFlopBoardMask(u16),
    H2nTurnBoardMask(u16),
    H2nRiverBoardMask(u16),
    H2nHandMask(Street, u16),
}

struct SmallF64Stack {
    buf: [f64; 24],
    sp: usize,
    spill: Option<Vec<f64>>,
}

impl SmallF64Stack {
    #[inline]
    fn new() -> Self {
        Self {
            buf: [0.0f64; 24],
            sp: 0,
            spill: None,
        }
    }

    #[cold]
    #[inline(never)]
    fn push_spill(&mut self, val: f64) {
        let v = self.spill.get_or_insert_with(|| {
            let mut vec = Vec::with_capacity(48);
            vec.extend_from_slice(&self.buf[..self.sp]);
            vec
        });
        v.push(val);
    }

    #[inline]
    fn push(&mut self, val: f64) {
        if self.spill.is_none() && self.sp < self.buf.len() {
            self.buf[self.sp] = val;
            self.sp += 1;
        } else {
            self.push_spill(val);
        }
    }

    #[inline]
    fn pop(&mut self) -> f64 {
        if let Some(v) = &mut self.spill {
            v.pop().unwrap_or(0.0)
        } else if self.sp > 0 {
            self.sp -= 1;
            self.buf[self.sp]
        } else {
            0.0
        }
    }

    #[inline]
    fn top(&self) -> f64 {
        if let Some(v) = &self.spill {
            v.last().copied().unwrap_or(0.0)
        } else if self.sp > 0 {
            self.buf[self.sp - 1]
        } else {
            0.0
        }
    }

    #[inline]
    fn last_mut(&mut self) -> Option<&mut f64> {
        if let Some(v) = &mut self.spill {
            v.last_mut()
        } else if self.sp > 0 {
            Some(&mut self.buf[self.sp - 1])
        } else {
            None
        }
    }
}

struct SmallBoolStack {
    buf: [bool; 32],
    sp: usize,
    spill: Option<Vec<bool>>,
}

impl SmallBoolStack {
    #[inline]
    fn new() -> Self {
        Self {
            buf: [false; 32],
            sp: 0,
            spill: None,
        }
    }

    #[cold]
    #[inline(never)]
    fn push_spill(&mut self, val: bool) {
        let v = self.spill.get_or_insert_with(|| {
            let mut vec = Vec::with_capacity(64);
            vec.extend_from_slice(&self.buf[..self.sp]);
            vec
        });
        v.push(val);
    }

    #[inline]
    fn push(&mut self, val: bool) {
        if self.spill.is_none() && self.sp < self.buf.len() {
            self.buf[self.sp] = val;
            self.sp += 1;
        } else {
            self.push_spill(val);
        }
    }

    #[inline]
    fn pop(&mut self) {
        if let Some(v) = &mut self.spill {
            let _ = v.pop();
        } else {
            self.sp = self.sp.saturating_sub(1);
        }
    }

    #[inline]
    fn top(&self) -> bool {
        if let Some(v) = &self.spill {
            v.last().copied().unwrap_or(false)
        } else if self.sp > 0 {
            self.buf[self.sp - 1]
        } else {
            false
        }
    }

    #[inline]
    fn invert_top(&mut self) {
        if let Some(v) = &mut self.spill {
            if let Some(last) = v.last_mut() {
                *last = !*last;
            }
        } else if self.sp > 0 {
            self.buf[self.sp - 1] = !self.buf[self.sp - 1];
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledPred {
    ops: Vec<PredOp>,
    arith_ops: Vec<ArithOp>,
    lines: Vec<LinePattern>,
    combo_masks: Vec<[u64; 3]>,
    u64_masks: Vec<u64>,
    const_result: Option<bool>,
    pub(crate) uses_lines: bool,
}

impl CompiledPred {
    #[allow(dead_code)]
    pub fn compile(pred: &Pred) -> Self {
        Self::compile_with_line_pool(pred, None, None)
    }

    pub(crate) fn uses_hole_cards(&self) -> bool {
        self.ops.iter().any(|op| {
            matches!(
                op,
                PredOp::HasHoleCards
                    | PredOp::PostflopCategoryIn(_)
                    | PredOp::HandClassIn(_)
                    | PredOp::Combo169In(_)
                    | PredOp::HasFlushDraw
                    | PredOp::HasOesd
                    | PredOp::HasGutshot
                    | PredOp::H2nHandMask(_, _)
                    | PredOp::FieldCmpConst {
                        field: NumericField::HandClassCode
                            | NumericField::PostflopCategoryCode
                            | NumericField::Combo169,
                        ..
                    }
            )
        }) || self.arith_ops.iter().any(|op| {
            matches!(
                op,
                ArithOp::PushField(
                    NumericField::HandClassCode
                        | NumericField::PostflopCategoryCode
                        | NumericField::Combo169
                )
            )
        })
    }

    pub(crate) fn compile_with_line_pool(
        pred: &Pred,
        cacheable_max_prior_street: Option<u8>,
        mut line_pool: Option<&mut Vec<LinePattern>>,
    ) -> Self {
        match pred {
            Pred::True => {
                return Self {
                    ops: Vec::new(),
                    arith_ops: Vec::new(),
                    lines: Vec::new(),
                    combo_masks: Vec::new(),
                    u64_masks: Vec::new(),
                    const_result: Some(true),
                    uses_lines: false,
                };
            }
            Pred::False => {
                return Self {
                    ops: Vec::new(),
                    arith_ops: Vec::new(),
                    lines: Vec::new(),
                    combo_masks: Vec::new(),
                    u64_masks: Vec::new(),
                    const_result: Some(false),
                    uses_lines: false,
                };
            }
            _ => {}
        }
        let mut out = Self {
            ops: Vec::with_capacity(16),
            arith_ops: Vec::new(),
            lines: Vec::new(),
            combo_masks: Vec::new(),
            u64_masks: Vec::new(),
            const_result: None,
            uses_lines: false,
        };
        out.emit_pred(pred, cacheable_max_prior_street, line_pool.as_deref_mut());
        out.uses_lines = !out.lines.is_empty()
            || out
                .ops
                .iter()
                .any(|op| matches!(op, PredOp::LineMatch(_) | PredOp::CachedLine(_)));
        out
    }

    fn emit_arith(&mut self, expr: &ArithExpr) {
        match expr {
            ArithExpr::Const(v) => self.arith_ops.push(ArithOp::PushConst(*v)),
            ArithExpr::Field(f) => self.arith_ops.push(ArithOp::PushField(*f)),
            ArithExpr::Neg(a) => {
                self.emit_arith(a);
                self.arith_ops.push(ArithOp::Neg);
            }
            ArithExpr::Abs(a) => {
                self.emit_arith(a);
                self.arith_ops.push(ArithOp::Abs);
            }
            ArithExpr::Add(a, b) => {
                self.emit_arith(a);
                self.emit_arith(b);
                self.arith_ops.push(ArithOp::Add);
            }
            ArithExpr::Sub(a, b) => {
                self.emit_arith(a);
                self.emit_arith(b);
                self.arith_ops.push(ArithOp::Sub);
            }
            ArithExpr::Mul(a, b) => {
                self.emit_arith(a);
                self.emit_arith(b);
                self.arith_ops.push(ArithOp::Mul);
            }
            ArithExpr::Div(a, b) => {
                self.emit_arith(a);
                self.emit_arith(b);
                self.arith_ops.push(ArithOp::Div);
            }
            ArithExpr::Min(a, b) => {
                self.emit_arith(a);
                self.emit_arith(b);
                self.arith_ops.push(ArithOp::Min);
            }
            ArithExpr::Max(a, b) => {
                self.emit_arith(a);
                self.emit_arith(b);
                self.arith_ops.push(ArithOp::Max);
            }
        }
    }

    fn emit_pred(
        &mut self,
        pred: &Pred,
        cacheable_max_prior_street: Option<u8>,
        mut line_pool: Option<&mut Vec<LinePattern>>,
    ) {
        match pred {
            Pred::True => self.ops.push(PredOp::PushBool(true)),
            Pred::False => self.ops.push(PredOp::PushBool(false)),
            Pred::Not(inner) => {
                self.emit_pred(inner, cacheable_max_prior_street, line_pool);
                self.ops.push(PredOp::Not);
            }
            Pred::And(items) => {
                if items.is_empty() {
                    self.ops.push(PredOp::PushBool(true));
                    return;
                }
                let mut patches = Vec::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    self.emit_pred(item, cacheable_max_prior_street, line_pool.as_deref_mut());
                    if i + 1 < items.len() {
                        let jmp_idx = self.ops.len();
                        self.ops.push(PredOp::JumpIfFalseKeep(0));
                        self.ops.push(PredOp::Pop);
                        patches.push(jmp_idx);
                    }
                }
                let end = self.ops.len() as u16;
                for idx in patches {
                    self.ops[idx] = PredOp::JumpIfFalseKeep(end);
                }
            }
            Pred::Or(items) => {
                if items.is_empty() {
                    self.ops.push(PredOp::PushBool(false));
                    return;
                }
                let mut patches = Vec::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    self.emit_pred(item, cacheable_max_prior_street, line_pool.as_deref_mut());
                    if i + 1 < items.len() {
                        let jmp_idx = self.ops.len();
                        self.ops.push(PredOp::JumpIfTrueKeep(0));
                        self.ops.push(PredOp::Pop);
                        patches.push(jmp_idx);
                    }
                }
                let end = self.ops.len() as u16;
                for idx in patches {
                    self.ops[idx] = PredOp::JumpIfTrueKeep(end);
                }
            }
            Pred::ArithCmp { lhs, op, rhs } => {
                if let (ArithExpr::Field(field), ArithExpr::Const(val)) = (lhs, rhs) {
                    self.ops.push(PredOp::FieldCmpConst {
                        field: *field,
                        op: *op,
                        val_bits: val.to_bits(),
                    });
                } else {
                    let start = self.arith_ops.len() as u16;
                    self.emit_arith(lhs);
                    let mid = self.arith_ops.len() as u16;
                    self.emit_arith(rhs);
                    let end = self.arith_ops.len() as u16;
                    self.ops.push(PredOp::EvalArithCmp {
                        start,
                        lhs_len: mid - start,
                        rhs_len: end - mid,
                        op: *op,
                    });
                }
            }
            Pred::ActionIs(m) => self.ops.push(PredOp::ActionIs(*m)),
            Pred::StreetIs(s) => self.ops.push(PredOp::StreetIs(*s)),
            Pred::IsStrictAllIn => self.ops.push(PredOp::IsStrictAllIn),
            Pred::IsH2nAllIn => self.ops.push(PredOp::IsH2nAllIn),
            Pred::IsEffectiveAllIn => self.ops.push(PredOp::IsEffectiveAllIn),
            Pred::IsModeAllIn => self.ops.push(PredOp::IsModeAllIn),
            Pred::IsFullRaise => self.ops.push(PredOp::IsFullRaise),
            Pred::IsIncompleteAllIn => self.ops.push(PredOp::IsIncompleteAllIn),
            Pred::RaiseAvail => self.ops.push(PredOp::RaiseAvail),
            Pred::NaiRaiseAvail => self.ops.push(PredOp::NaiRaiseAvail),
            Pred::FullRaiseAvail => self.ops.push(PredOp::FullRaiseAvail),
            Pred::CallIsAllIn => self.ops.push(PredOp::CallIsAllIn),
            Pred::FacingAllIn => self.ops.push(PredOp::FacingAllIn),
            Pred::FacingShortAllIn => self.ops.push(PredOp::FacingShortAllIn),
            Pred::HeroPosIn(m) => self.ops.push(PredOp::HeroPosIn(*m)),
            Pred::OpenerPosIn(m) => self.ops.push(PredOp::OpenerPosIn(*m)),
            Pred::AggrPosIn(m) => self.ops.push(PredOp::AggrPosIn(*m)),
            Pred::OppPosIn(m) => self.ops.push(PredOp::OppPosIn(*m)),
            Pred::IsIpAll => self.ops.push(PredOp::IsIpAll),
            Pred::IsOopAll => self.ops.push(PredOp::IsOopAll),
            Pred::IsIpVpiped => self.ops.push(PredOp::IsIpVpiped),
            Pred::IsOopVpiped => self.ops.push(PredOp::IsOopVpiped),
            Pred::IsRelMid => self.ops.push(PredOp::IsRelMid),
            Pred::IsHuStreet => self.ops.push(PredOp::IsHuStreet),
            Pred::IsHuActive => self.ops.push(PredOp::IsHuActive),
            Pred::IsHuTable => self.ops.push(PredOp::IsHuTable),
            Pred::IsSbOnBtn => self.ops.push(PredOp::IsSbOnBtn),
            Pred::IsHeroByNickname => self.ops.push(PredOp::IsHeroByNickname),
            Pred::Walk => self.ops.push(PredOp::Walk),
            Pred::ActedPre => self.ops.push(PredOp::ActedPre),
            Pred::Vpip => self.ops.push(PredOp::Vpip),
            Pred::Pfr => self.ops.push(PredOp::Pfr),
            Pred::VpipH2n => self.ops.push(PredOp::VpipH2n),
            Pred::SawFlop => self.ops.push(PredOp::SawFlop),
            Pred::ActedFlop => self.ops.push(PredOp::ActedFlop),
            Pred::SawTurn => self.ops.push(PredOp::SawTurn),
            Pred::SawRiver => self.ops.push(PredOp::SawRiver),
            Pred::WentToSd => self.ops.push(PredOp::WentToSd),
            Pred::Wtsd => self.ops.push(PredOp::Wtsd),
            Pred::WonAnyPot => self.ops.push(PredOp::WonAnyPot),
            Pred::WonAtSd => self.ops.push(PredOp::WonAtSd),
            Pred::LostAtSd => self.ops.push(PredOp::LostAtSd),
            Pred::WonNetPositive => self.ops.push(PredOp::WonNetPositive),
            Pred::AllInHand => self.ops.push(PredOp::AllInHand),
            Pred::HasHoleCards => self.ops.push(PredOp::HasHoleCards),
            Pred::IsCash => self.ops.push(PredOp::IsCash),
            Pred::IsTournament => self.ops.push(PredOp::IsTournament),
            Pred::IsPko => self.ops.push(PredOp::IsPko),
            Pred::Unopened => self.ops.push(PredOp::Unopened),
            Pred::OpenFirstIn => self.ops.push(PredOp::OpenFirstIn),
            Pred::PotTypeIs(pt) => self.ops.push(PredOp::PotTypeIs(*pt)),
            Pred::IsPfa => self.ops.push(PredOp::IsPfa),
            Pred::PfaIn => self.ops.push(PredOp::PfaIn),
            Pred::PfaBefore => self.ops.push(PredOp::PfaBefore),
            Pred::PfaAllIn => self.ops.push(PredOp::PfaAllIn),
            Pred::AggrIsPfa => self.ops.push(PredOp::AggrIsPfa),
            Pred::AggrIsAllIn => self.ops.push(PredOp::AggrIsAllIn),
            Pred::HeroActedBeforeOnStreet => self.ops.push(PredOp::HeroActedBeforeOnStreet),
            Pred::HeroLastActionOnStreet => self.ops.push(PredOp::HeroLastActionOnStreet),
            Pred::LastNonFoldActionOnStreet => self.ops.push(PredOp::LastNonFoldActionOnStreet),
            Pred::NoRaiseBeforeOnStreet => self.ops.push(PredOp::NoRaiseBeforeOnStreet),
            Pred::IsFirstRaiseOnStreet => self.ops.push(PredOp::IsFirstRaiseOnStreet),
            Pred::HeroPrevOnStreet(m) => self.ops.push(PredOp::HeroPrevOnStreet(*m)),
            Pred::HeroStreetLine { street, line } => {
                self.ops.push(PredOp::HeroStreetLine(*street, *line))
            }
            Pred::FirstBettorRole { street, role } => {
                self.ops.push(PredOp::FirstBettorRole(*street, *role))
            }
            Pred::LineMatch(pat) => {
                let can_cache = !pat.cross_street
                    && !matches!(pat.anchor, LineAnchor::DecisionFullLine { .. })
                    && pat.street.is_some_and(|st| {
                        cacheable_max_prior_street.is_some_and(|max_p| (st as u8) <= max_p)
                    });
                if can_cache {
                    if let Some(pool) = line_pool {
                        let id = intern_line_pattern(pool, pat);
                        if id != u16::MAX {
                            self.ops.push(PredOp::CachedLine(id));
                            return;
                        }
                    }
                }
                let idx = self.lines.len() as u16;
                self.lines.push(pat.clone());
                self.ops.push(PredOp::LineMatch(idx));
            }
            Pred::BoardTextureAll(m) => self.ops.push(PredOp::BoardTextureAll(*m)),
            Pred::BoardTextureAny(m) => self.ops.push(PredOp::BoardTextureAny(*m)),
            Pred::BoardTextureNone(m) => self.ops.push(PredOp::BoardTextureNone(*m)),
            Pred::PostflopCategoryIn(m) => self.ops.push(PredOp::PostflopCategoryIn(*m)),
            Pred::HandClassIn(m) => self.ops.push(PredOp::HandClassIn(*m)),
            Pred::Combo169In(mask) => {
                let idx = self.combo_masks.len() as u16;
                self.combo_masks.push(*mask);
                self.ops.push(PredOp::Combo169In(idx));
            }
            Pred::HasFlushDraw => self.ops.push(PredOp::HasFlushDraw),
            Pred::HasOesd => self.ops.push(PredOp::HasOesd),
            Pred::HasGutshot => self.ops.push(PredOp::HasGutshot),
            Pred::H2nFlopBoardMask(mask) => {
                let idx = self.u64_masks.len() as u16;
                self.u64_masks.push(*mask);
                self.ops.push(PredOp::H2nFlopBoardMask(idx));
            }
            Pred::H2nTurnBoardMask(mask) => {
                let idx = self.u64_masks.len() as u16;
                self.u64_masks.push(*mask);
                self.ops.push(PredOp::H2nTurnBoardMask(idx));
            }
            Pred::H2nRiverBoardMask(mask) => {
                let idx = self.u64_masks.len() as u16;
                self.u64_masks.push(*mask);
                self.ops.push(PredOp::H2nRiverBoardMask(idx));
            }
            Pred::H2nHandMask { street, mask } => {
                let idx = self.u64_masks.len() as u16;
                self.u64_masks.push(*mask);
                self.ops.push(PredOp::H2nHandMask(*street, idx));
            }
        }
    }

    #[inline]
    fn eval_arith_slice(ops: &[ArithOp], ctx: &EvalView<'_>) -> f64 {
        // The common field-versus-constant predicates have a single push per side.
        match ops {
            [ArithOp::PushField(f)] => return ctx.read_field(*f),
            [ArithOp::PushConst(v)] => return *v,
            [ArithOp::PushField(a), ArithOp::PushField(b), ArithOp::Div] => {
                return arithmetic_ratio(ctx.read_field(*a), ctx.read_field(*b));
            }
            _ => {}
        }
        let mut stack = SmallF64Stack::new();
        for &op in ops {
            match op {
                ArithOp::PushConst(v) => stack.push(v),
                ArithOp::PushField(f) => stack.push(ctx.read_field(f)),
                ArithOp::Neg => {
                    if let Some(top) = stack.last_mut() {
                        *top = -*top;
                    }
                }
                ArithOp::Abs => {
                    if let Some(top) = stack.last_mut() {
                        *top = top.abs();
                    }
                }
                ArithOp::Add => {
                    let rhs = stack.pop();
                    if let Some(top) = stack.last_mut() {
                        *top += rhs;
                    }
                }
                ArithOp::Sub => {
                    let rhs = stack.pop();
                    if let Some(top) = stack.last_mut() {
                        *top -= rhs;
                    }
                }
                ArithOp::Mul => {
                    let rhs = stack.pop();
                    if let Some(top) = stack.last_mut() {
                        *top *= rhs;
                    }
                }
                ArithOp::Div => {
                    let rhs = stack.pop();
                    if let Some(top) = stack.last_mut() {
                        *top = arithmetic_ratio(*top, rhs);
                    }
                }
                ArithOp::Min => {
                    let rhs = stack.pop();
                    if let Some(top) = stack.last_mut() {
                        *top = top.min(rhs);
                    }
                }
                ArithOp::Max => {
                    let rhs = stack.pop();
                    if let Some(top) = stack.last_mut() {
                        *top = top.max(rhs);
                    }
                }
            }
        }
        stack.top()
    }

    #[inline]
    pub fn eval(&self, ctx: &EvalView<'_>) -> bool {
        self.eval_with_cache(ctx, &[], &mut [], 0)
    }

    #[inline]
    pub(crate) fn eval_with_cache(
        &self,
        ctx: &EvalView<'_>,
        cached_lines: &[LinePattern],
        line_cache: &mut [u32],
        line_epoch: u32,
    ) -> bool {
        if let Some(c) = self.const_result {
            return c;
        }
        let mut bstack = SmallBoolStack::new();
        let mut ip = 0usize;
        let ops = &self.ops;
        while ip < ops.len() {
            match ops[ip] {
                PredOp::PushBool(v) => bstack.push(v),
                PredOp::Not => bstack.invert_top(),
                PredOp::JumpIfFalseKeep(target) => {
                    if !bstack.top() {
                        ip = target as usize;
                        continue;
                    }
                }
                PredOp::JumpIfTrueKeep(target) => {
                    if bstack.top() {
                        ip = target as usize;
                        continue;
                    }
                }
                PredOp::Pop => bstack.pop(),
                PredOp::EvalArithCmp {
                    start,
                    lhs_len,
                    rhs_len,
                    op,
                } => {
                    let s = start as usize;
                    let m = s + lhs_len as usize;
                    let e = m + rhs_len as usize;
                    let lv = Self::eval_arith_slice(&self.arith_ops[s..m], ctx);
                    let rv = Self::eval_arith_slice(&self.arith_ops[m..e], ctx);
                    let ok = if lv.is_nan() || rv.is_nan() {
                        false
                    } else {
                        match op {
                            CmpOp::Eq => (lv - rv).abs() <= 1e-12,
                            CmpOp::Ne => (lv - rv).abs() > 1e-12,
                            CmpOp::Lt => lv < rv,
                            CmpOp::Le => lv <= rv,
                            CmpOp::Gt => lv > rv,
                            CmpOp::Ge => lv >= rv,
                        }
                    };
                    bstack.push(ok);
                }
                PredOp::FieldCmpConst {
                    field,
                    op,
                    val_bits,
                } => {
                    let lv = ctx.read_field(field);
                    let rv = f64::from_bits(val_bits);
                    let ok = if lv.is_nan() || rv.is_nan() {
                        false
                    } else {
                        match op {
                            CmpOp::Eq => (lv - rv).abs() <= 1e-12,
                            CmpOp::Ne => (lv - rv).abs() > 1e-12,
                            CmpOp::Lt => lv < rv,
                            CmpOp::Le => lv <= rv,
                            CmpOp::Gt => lv > rv,
                            CmpOp::Ge => lv >= rv,
                        }
                    };
                    bstack.push(ok);
                }
                PredOp::ActionIs(mask) => {
                    bstack.push(ctx.dec.is_some_and(|d| mask.contains(d.action)));
                }
                PredOp::StreetIs(st) => {
                    bstack.push(ctx.dec.is_some_and(|d| d.street == st));
                }
                PredOp::IsStrictAllIn => {
                    bstack.push(ctx.dec.is_some_and(|d| d.strict_allin));
                }
                PredOp::IsH2nAllIn => {
                    bstack.push(ctx.dec.is_some_and(|d| d.h2n_allin));
                }
                PredOp::IsEffectiveAllIn => {
                    bstack.push(ctx.dec.is_some_and(|d| d.eff_allin));
                }
                PredOp::IsModeAllIn => {
                    bstack.push(ctx.dec.is_some_and(|d| d.is_mode_allin(ctx.allin_mode)));
                }
                PredOp::IsFullRaise => {
                    bstack.push(ctx.dec.is_some_and(|d| d.full_raise));
                }
                PredOp::IsIncompleteAllIn => {
                    bstack.push(ctx.dec.is_some_and(|d| d.incomplete_allin));
                }
                PredOp::RaiseAvail => {
                    bstack.push(ctx.dec.is_some_and(|d| d.raise_avail));
                }
                PredOp::NaiRaiseAvail => {
                    bstack.push(ctx.dec.is_some_and(|d| d.nai_raise_avail));
                }
                PredOp::FullRaiseAvail => {
                    bstack.push(ctx.dec.is_some_and(|d| d.full_raise_avail));
                }
                PredOp::CallIsAllIn => {
                    bstack.push(ctx.dec.is_some_and(|d| match ctx.allin_mode {
                        AllInMode::Strict => d.call_is_allin,
                        AllInMode::H2n15Bb => d.call_is_h2n_allin,
                    }));
                }
                PredOp::FacingAllIn => {
                    bstack.push(ctx.dec.is_some_and(|d| match ctx.allin_mode {
                        AllInMode::Strict => d.facing_allin,
                        AllInMode::H2n15Bb => d.facing_h2n_allin,
                    }));
                }
                PredOp::FacingShortAllIn => {
                    bstack.push(ctx.dec.is_some_and(|d| d.facing_short_allin));
                }
                PredOp::HeroPosIn(mask) => {
                    let hpos = canonical_hero_position(ctx.hand, ctx.player);
                    let pos_ok = (mask & (1u16 << (hpos & 15))) != 0;
                    let posted_straddle = (ctx.player.preflop_flags & pf_flags::POSTED_STRADDLE) != 0
                        || ctx.scratch.hero_posted_straddle;
                    let straddle_ok = posted_straddle && (mask & STRADDLE_POS_BIT) != 0;
                    bstack.push(pos_ok || straddle_ok);
                }
                PredOp::OpenerPosIn(mask) => {
                    // The final opener is not known to a preflop decision before the first full raise.
                    let before_open = ctx.dec.is_some_and(|d| d.street == Street::Preflop && d.n_bets == 0);
                    let op_pos = ctx.scratch.opener_pos();
                    bstack.push(!before_open && op_pos != 0 && (mask & (1u16 << (op_pos & 15))) != 0);
                }
                PredOp::AggrPosIn(mask) => {
                    let ap = ctx.dec.map_or(0, |d| d.aggr_pos);
                    bstack.push(ap != 0 && (mask & (1u16 << (ap & 15))) != 0);
                }
                PredOp::OppPosIn(mask) => {
                    let op = ctx.dec.map_or(0, |d| d.hu_opp_pos);
                    bstack.push(op != 0 && (mask & (1u16 << (op & 15))) != 0);
                }
                PredOp::IsIpAll => {
                    bstack.push(ctx.dec.is_some_and(|d| d.is_ip_all));
                }
                PredOp::IsOopAll => {
                    bstack.push(ctx.dec.is_some_and(|d| d.is_oop_all));
                }
                PredOp::IsIpVpiped => {
                    bstack.push(ctx.dec.is_some_and(|d| d.is_ip_vpiped));
                }
                PredOp::IsOopVpiped => {
                    bstack.push(ctx.dec.is_some_and(|d| d.is_oop_vpiped));
                }
                PredOp::IsRelMid => {
                    bstack.push(
                        ctx.dec.is_some_and(|d| (d.ev_flags & ev_flags::REL_POS_MIDDLE) != 0),
                    );
                }
                PredOp::IsHuStreet => {
                    bstack.push(ctx.dec.is_some_and(|d| d.n_street == 2));
                }
                PredOp::IsHuActive => {
                    bstack.push(ctx.dec.is_some_and(|d| d.n_active_with_chips == 2));
                }
                PredOp::IsHuTable => {
                    bstack.push(
                        (ctx.hand.flags & hand_flags::IS_HU_TABLE) != 0 || ctx.hand.n_players == 2,
                    );
                }
                PredOp::IsSbOnBtn => {
                    bstack.push((ctx.player.preflop_flags & pf_flags::SB_ON_BTN) != 0);
                }
                PredOp::IsHeroByNickname => {
                    bstack.push((ctx.player.preflop_flags & pf_flags::IS_HERO) != 0);
                }
                PredOp::Walk => {
                    bstack.push(ctx.scratch.is_walk);
                }
                PredOp::ActedPre => {
                    bstack.push(ctx.scratch.acted_pre);
                }
                PredOp::Vpip => {
                    bstack.push(ctx.scratch.vpip);
                }
                PredOp::Pfr => {
                    bstack.push(ctx.scratch.pfr);
                }
                PredOp::VpipH2n => {
                    bstack.push(
                        ctx.scratch.vpip
                            || (ctx.player.position != Position::Bb as u8
                                && ctx.scratch.hero_line_matches(
                                    Street::Preflop,
                                    StreetLineMatch::StartsWithCheck,
                                )),
                    );
                }
                PredOp::SawFlop => {
                    bstack.push(ctx.scratch.saw_flop);
                }
                PredOp::ActedFlop => {
                    bstack.push(ctx.scratch.acted_flop);
                }
                PredOp::SawTurn => {
                    bstack.push(ctx.scratch.saw_turn);
                }
                PredOp::SawRiver => {
                    bstack.push(ctx.scratch.saw_river);
                }
                PredOp::WentToSd => {
                    bstack.push(ctx.scratch.went_to_sd);
                }
                PredOp::Wtsd => {
                    bstack.push(ctx.scratch.saw_flop && ctx.scratch.went_to_sd);
                }
                PredOp::WonAnyPot => {
                    bstack.push((ctx.player.preflop_flags & pf_flags::WON_ANY_POT) != 0);
                }
                PredOp::WonAtSd => {
                    bstack.push((ctx.player.preflop_flags & pf_flags::WON_AT_SD) != 0);
                }
                PredOp::LostAtSd => {
                    bstack.push((ctx.player.preflop_flags & pf_flags::LOST_AT_SD) != 0);
                }
                PredOp::WonNetPositive => {
                    bstack.push(ctx.player.net_units > 0);
                }
                PredOp::AllInHand => {
                    bstack.push(
                        (ctx.player.preflop_flags & pf_flags::HAD_ALLIN) != 0
                            || ctx.scratch.hero_had_allin,
                    );
                }
                PredOp::HasHoleCards => {
                    bstack.push(ctx.player.hole_len > 0);
                }
                PredOp::IsCash => {
                    bstack.push(!GameFormat::from_u8(ctx.hand.format).is_tournament());
                }
                PredOp::IsTournament => {
                    bstack.push(GameFormat::from_u8(ctx.hand.format).is_tournament());
                }
                PredOp::IsPko => {
                    bstack.push(ctx.hand.has_bounty());
                }
                PredOp::Unopened => {
                    bstack.push(ctx.dec.is_some_and(|d| d.unopened));
                }
                PredOp::OpenFirstIn => {
                    bstack.push(ctx.scratch.open_first_in == Some(true));
                }
                PredOp::PotTypeIs(pt) => {
                    bstack.push(ctx.scratch.pot_type() == pt);
                }
                PredOp::IsPfa => {
                    bstack.push(ctx.scratch.pfa_seat == ctx.player.seat_idx);
                }
                PredOp::PfaIn => {
                    bstack.push(ctx.dec.is_some_and(|d| d.pfa_in));
                }
                PredOp::PfaBefore => {
                    bstack.push(ctx.dec.is_some_and(|d| d.pfa_before));
                }
                PredOp::PfaAllIn => {
                    bstack.push(ctx.dec.is_some_and(|d| d.pfa_allin));
                }
                PredOp::AggrIsPfa => {
                    bstack.push(ctx.dec.is_some_and(|d| d.aggr_is_pfa));
                }
                PredOp::AggrIsAllIn => {
                    bstack.push(ctx.dec.is_some_and(|d| d.aggr_allin));
                }
                PredOp::HeroActedBeforeOnStreet => {
                    bstack.push(ctx.dec.is_some_and(|d| d.nth > 0));
                }
                PredOp::HeroLastActionOnStreet => {
                    bstack.push(ctx.dec.is_some_and(|d| d.is_last_for_hero_on_street));
                }
                PredOp::LastNonFoldActionOnStreet => {
                    bstack.push(ctx.dec.is_some_and(|d| d.is_last_nonfold_on_street));
                }
                PredOp::NoRaiseBeforeOnStreet => {
                    bstack.push(ctx.dec.is_some_and(|d| d.n_bets == 0 && d.n_short == 0));
                }
                PredOp::IsFirstRaiseOnStreet => {
                    bstack.push(ctx.dec.is_some_and(|d| !d.had_raise_on_street));
                }
                PredOp::HeroPrevOnStreet(m) => {
                    bstack.push(ctx.dec.is_some_and(|d| d.matches_hero_prev(m)));
                }
                PredOp::HeroStreetLine(st, m) => {
                    bstack.push(ctx.scratch.hero_line_matches(st, m));
                }
                PredOp::FirstBettorRole(st, role) => {
                    bstack.push(ctx.scratch.first_bettor_matches(st, role, ctx.player.seat_idx));
                }
                PredOp::LineMatch(idx) => {
                    let pat = &self.lines[idx as usize];
                    let ok = if matches!(pat.anchor, LineAnchor::DecisionFullLine { .. }) {
                        if let Some(d) = ctx.dec {
                            if pat.cross_street {
                                if d.action == ActionKind::Fold
                                    && ctx
                                        .scratch
                                        .all_tokens
                                        .get(d.all_tok_end)
                                        .is_none_or(|t| t.actor_seat != ctx.player.seat_idx)
                                {
                                    false
                                } else {
                                    eval_line_pattern_anchored(
                                        pat,
                                        &ctx.scratch.all_tokens[..],
                                        Some(d.all_tok_end),
                                        ctx.player.seat_idx,
                                        ctx.scratch.pfa_seat,
                                        ctx.allin_mode,
                                        &ctx.scratch.seat_positions,
                                    )
                                }
                            } else {
                                let req_st = pat.street.unwrap_or(d.street);
                                if d.street != req_st {
                                    false
                                } else {
                                    let st_idx = (req_st as usize).min(3);
                                    if d.action == ActionKind::Fold
                                        && ctx.scratch.street_tokens[st_idx]
                                            .get(d.street_tok_end)
                                            .is_none_or(|t| t.actor_seat != ctx.player.seat_idx)
                                    {
                                        false
                                    } else {
                                        eval_line_pattern_anchored(
                                            pat,
                                            &ctx.scratch.street_tokens[st_idx][..],
                                            Some(d.street_tok_end),
                                            ctx.player.seat_idx,
                                            ctx.scratch.pfa_seat,
                                            ctx.allin_mode,
                                            &ctx.scratch.seat_positions,
                                        )
                                    }
                                }
                            }
                        } else {
                            false
                        }
                    } else if pat.cross_street {
                        let up_to = ctx.dec.map_or(ctx.scratch.all_tokens.len(), |d| d.all_tok_end);
                        eval_line_pattern(
                            pat,
                            &ctx.scratch.all_tokens[..up_to],
                            ctx.player.seat_idx,
                            ctx.scratch.pfa_seat,
                            ctx.allin_mode,
                            &ctx.scratch.seat_positions,
                        )
                    } else if let Some(req_st) = pat.street {
                        let st_idx = (req_st as usize).min(3);
                        let toks = if let Some(d) = ctx.dec {
                            if d.street == req_st {
                                &ctx.scratch.street_tokens[st_idx][..d.street_tok_end]
                            } else {
                                &ctx.scratch.street_tokens[st_idx][..]
                            }
                        } else {
                            &ctx.scratch.street_tokens[st_idx][..]
                        };
                        eval_line_pattern(
                            pat,
                            toks,
                            ctx.player.seat_idx,
                            ctx.scratch.pfa_seat,
                            ctx.allin_mode,
                            &ctx.scratch.seat_positions,
                        )
                    } else if let Some(d) = ctx.dec {
                        let st_idx = (d.street as usize).min(3);
                        eval_line_pattern(
                            pat,
                            &ctx.scratch.street_tokens[st_idx][..d.street_tok_end],
                            ctx.player.seat_idx,
                            ctx.scratch.pfa_seat,
                            ctx.allin_mode,
                            &ctx.scratch.seat_positions,
                        )
                    } else {
                        false
                    };
                    bstack.push(ok);
                }
                PredOp::CachedLine(id) => {
                    let ok = eval_cached_prior_line(
                        id,
                        cached_lines,
                        line_cache,
                        line_epoch,
                        ctx.scratch,
                        ctx.player.seat_idx,
                        ctx.allin_mode,
                    );
                    bstack.push(ok);
                }
                PredOp::BoardTextureAll(mask) => {
                    bstack.push((ctx.hand.board_texture_bits & mask) == mask);
                }
                PredOp::BoardTextureAny(mask) => {
                    bstack.push((ctx.hand.board_texture_bits & mask) != 0);
                }
                PredOp::BoardTextureNone(mask) => {
                    bstack.push((ctx.hand.board_texture_bits & mask) == 0);
                }
                PredOp::PostflopCategoryIn(mask) => {
                    let cat = ctx.current_postflop_category();
                    bstack.push(cat.is_some_and(|c| (mask & (1u8 << (c as u8))) != 0));
                }
                PredOp::HandClassIn(mask) => {
                    let hc = ctx.current_hand_class_raw().and_then(unpack_hand_class);
                    bstack.push(hc.is_some_and(|c| (mask & (1u16 << (c as u8))) != 0));
                }
                PredOp::Combo169In(idx) => {
                    let mask = self.combo_masks[idx as usize];
                    let ok = if ctx.player.hole_len == 2 {
                        Card::matrix_169_index(
                            Card(ctx.player.hole_cards[0]),
                            Card(ctx.player.hole_cards[1]),
                        )
                        .is_some_and(|c| {
                            let ci = c as usize;
                            (mask[ci >> 6] & (1u64 << (ci & 63))) != 0
                        })
                    } else {
                        false
                    };
                    bstack.push(ok);
                }
                PredOp::HasFlushDraw => {
                    bstack.push(
                        ctx.current_hand_class_raw()
                            .is_some_and(|r| unpack_draws(r).0),
                    );
                }
                PredOp::HasOesd => {
                    bstack.push(
                        ctx.current_hand_class_raw()
                            .is_some_and(|r| unpack_draws(r).1),
                    );
                }
                PredOp::HasGutshot => {
                    bstack.push(
                        ctx.current_hand_class_raw()
                            .is_some_and(|r| unpack_draws(r).2),
                    );
                }
                PredOp::H2nFlopBoardMask(idx) => {
                    let mask = self.u64_masks[idx as usize];
                    bstack.push(ctx.scratch.eval_h2n_flop_board_mask_cached(ctx.hand, mask));
                }
                PredOp::H2nTurnBoardMask(idx) => {
                    let mask = self.u64_masks[idx as usize];
                    bstack.push(ctx.scratch.eval_h2n_turn_board_mask_cached(ctx.hand, mask));
                }
                PredOp::H2nRiverBoardMask(idx) => {
                    let mask = self.u64_masks[idx as usize];
                    bstack.push(ctx.scratch.eval_h2n_river_board_mask_cached(ctx.hand, mask));
                }
                PredOp::H2nHandMask(st, idx) => {
                    let mask = self.u64_masks[idx as usize];
                    bstack.push(eval_h2n_hand_mask(ctx.hand, ctx.player, st, mask));
                }
            }
            ip += 1;
        }
        bstack.top()
    }
}

// ============================================================================
// Exact Hand2Note 3 RelevantFlopType / TurnType / RiverType / HandValue Evaluators
// ============================================================================

#[inline]
fn h2n_rank_bit_hi(r: u8, base_shift: u32) -> u64 {
    // 12=A -> base+0, 11=K -> base+1, ..., 6=8 -> base+6, 0..=5=7..2 -> base+7
    1u64 << (base_shift + (12 - r.max(5)) as u32)
}

#[inline]
fn h2n_rank_bit_2nd(r: u8, base_shift: u32) -> u64 {
    // 11=K -> base+0, ..., 6=8 -> base+5, 0..=5=7..2 -> base+6
    if r <= 11 {
        1u64 << (base_shift + (11 - r.max(5)) as u32)
    } else {
        0
    }
}

#[inline]
fn h2n_rank_bit_3rd(r: u8, base_shift: u32) -> u64 {
    // 10=Q -> base+0, ..., 6=8 -> base+4, 0..=5=7..2 -> base+5
    if r <= 10 {
        1u64 << (base_shift + (10 - r.max(5)) as u32)
    } else {
        0
    }
}

#[inline]
fn h2n_pair_dist(a: u8, b: u8) -> u8 {
    let hi = a.max(b);
    let lo = a.min(b);
    let d = hi - lo;
    if hi == 12 {
        d.min(lo + 1)
    } else {
        d
    }
}

fn compute_h2n_flop_board_bits(hand: &HandRec) -> Option<u64> {
    if hand.board_lens[0] < 3 {
        return None;
    }
    let c0 = Card(hand.boards[0]);
    let c1 = Card(hand.boards[1]);
    let c2 = Card(hand.boards[2]);
    if !c0.is_valid() || !c1.is_valid() || !c2.is_valid() {
        return None;
    }
    let mut r = [c0.rank(), c1.rank(), c2.rank()];
    // Sort descending: r[0] >= r[1] >= r[2]
    if r[0] < r[1] {
        r.swap(0, 1);
    }
    if r[1] < r[2] {
        r.swap(1, 2);
    }
    if r[0] < r[1] {
        r.swap(0, 1);
    }
    let s0 = c0.suit();
    let s1 = c1.suit();
    let s2 = c2.suit();

    let mut bits = 0u64;
    // Pairing (bits 0..=2)
    if r[0] == r[1] && r[1] == r[2] {
        bits |= 1 << 0; // ThreeOnBoard
    } else if r[0] == r[1] {
        bits |= 1 << 1; // BoardPairedAboveThirdCard
    } else if r[1] == r[2] {
        bits |= 1 << 2; // BoardPairedBelowThirdCard
    }

    // Suit texture (bits 3..=5)
    if s0 == s1 && s1 == s2 {
        bits |= 1 << 3; // AllThreeCardsOfOneSuit
    } else if s0 != s1 && s1 != s2 && s0 != s2 {
        bits |= 1 << 5; // AllThreeCardsOfDifferrentSuit
    } else {
        bits |= 1 << 4; // ExactlyTwoCardsOfOneSuit
    }

    // Connectedness (bits 6..=10)
    if r[0] > r[1] && r[1] > r[2] {
        let mut span = r[0] - r[2];
        if r[0] == 12 {
            span = span.min(r[1] + 1);
        }
        match span {
            2 => bits |= 1 << 6, // AllThreeCardsInARow
            3 => bits |= 1 << 7, // CardsAreInARow1Gap
            4 => bits |= 1 << 8, // CardsAreInARow2Gap
            _ => {}
        }
    }
    let pairs = [(r[0], r[1]), (r[1], r[2]), (r[0], r[2])];
    for &(a, b) in &pairs {
        if a != b {
            let d = h2n_pair_dist(a, b);
            if d == 1 {
                bits |= 1 << 9; // AnyTwoCardsAreConnected
            } else if d == 2 {
                bits |= 1 << 10; // TwoCardsAreGapped
            }
        }
    }

    // Ranks: HighCard (11..=18), SecondCard (19..=25), ThirdCard (26..=31)
    // H2N3 uses distinct sorted board ranks u[0] > u[1] > u[2]: on paired flops nu == 2
    // (no ThirdCard bit), on trips flops nu == 1 (no SecondCard/ThirdCard bits).
    let mut u = [0u8; 3];
    let mut nu = 0usize;
    for &rk in &r {
        if nu == 0 || u[nu - 1] != rk {
            u[nu] = rk;
            nu += 1;
        }
    }
    bits |= h2n_rank_bit_hi(u[0], 11);
    if nu >= 2 {
        bits |= h2n_rank_bit_2nd(u[1], 19);
    }
    if nu >= 3 {
        bits |= h2n_rank_bit_3rd(u[2], 26);
    }
    Some(bits)
}

#[inline]
fn match_h2n_flop_board_bits(bits: Option<u64>, mask: u64) -> bool {
    let Some(bits) = bits else { return false };
    if mask == 0 {
        return false;
    }
    const GROUPS: [u64; 6] = [
        0x0000_0007, // pairing
        0x0000_0038, // suits
        0x0000_07C0, // straight/connectedness
        0x0007_F800, // HighCard
        0x03F8_0000, // SecondCard
        0xFC00_0000, // ThirdCard
    ];
    const KNOWN_MASK: u64 = 0x0000_0007
        | 0x0000_0038
        | 0x0000_07C0
        | 0x0007_F800
        | 0x03F8_0000
        | 0xFC00_0000;
    if (mask & !KNOWN_MASK) != 0 {
        return false;
    }
    for g in GROUPS {
        let req = mask & g;
        if req != 0 && (bits & req) == 0 {
            return false;
        }
    }
    true
}

#[allow(dead_code)]
fn eval_h2n_flop_board_mask(hand: &HandRec, mask: u64) -> bool {
    if mask == 0 {
        return false;
    }
    match_h2n_flop_board_bits(compute_h2n_flop_board_bits(hand), mask)
}

fn compute_h2n_turn_board_bits(hand: &HandRec) -> Option<u64> {
    if hand.board_lens[0] < 4 {
        return None;
    }
    let cards = [
        Card(hand.boards[0]),
        Card(hand.boards[1]),
        Card(hand.boards[2]),
        Card(hand.boards[3]),
    ];
    if cards.iter().any(|c| !c.is_valid()) {
        return None;
    }
    let flop_max = cards[0].rank().max(cards[1].rank()).max(cards[2].rank());
    let turn_r = cards[3].rank();
    let turn_s = cards[3].suit();

    let mut r_cnt = [0u8; 13];
    let mut s_cnt = [0u8; 4];
    let mut flop_s_cnt = [0u8; 4];
    for (i, c) in cards.iter().enumerate() {
        r_cnt[c.rank() as usize] += 1;
        s_cnt[c.suit() as usize] += 1;
        if i < 3 {
            flop_s_cnt[c.suit() as usize] += 1;
        }
    }
    let mut sr = [cards[0].rank(), cards[1].rank(), cards[2].rank(), turn_r];
    sr.sort_unstable_by(|a, b| b.cmp(a));

    let mut bits = 0u64;
    // Pairing (bits 0..=3)
    let mut pairs_cnt = 0u8;
    let mut max_rc = 0u8;
    for &c in &r_cnt {
        if c == 2 {
            pairs_cnt += 1;
        }
        if c > max_rc {
            max_rc = c;
        }
    }
    if max_rc == 4 {
        bits |= 1 << 3; // xxxx
    } else if max_rc == 3 {
        bits |= 1 << 2; // xxxy
    } else if pairs_cnt == 2 {
        bits |= 1 << 1; // xxyy
    } else if pairs_cnt == 1 {
        bits |= 1 << 0; // xxyz
    }

    // Suits (bits 4..=6)
    let max_sc = *s_cnt.iter().max().unwrap_or(&0);
    if max_sc == 4 {
        bits |= 1 << 4; // AllFourCardsOfOneSuit
    }
    if flop_s_cnt[turn_s as usize] == 2 && s_cnt[turn_s as usize] == 3 {
        bits |= 1 << 5; // TurnIsTheThirdCardOfSuit
    }
    if s_cnt.iter().filter(|&&c| c > 0).count() == 4 {
        bits |= 1 << 6; // FourDifferentSuitOnBoard
    }

    // Straight/overcard (bits 7..=10)
    if max_rc == 1 {
        let mut span = sr[0] - sr[3];
        if sr[0] == 12 {
            span = span.min(sr[1] + 1);
        }
        if span == 3 {
            bits |= 1 << 7; // AllFourCardsInRow
        } else if span == 4 {
            bits |= 1 << 8; // AllFourCardsInRowWithGap
        }
    }
    if turn_r > flop_max {
        bits |= 1 << 9; // TurnIsAnOverCard
    }
    'gap: for i in 0..4 {
        for j in (i + 1)..4 {
            if sr[i] != sr[j] && h2n_pair_dist(sr[i], sr[j]) <= 2 {
                bits |= 1 << 10; // AtLeast2CardsWith1Gap
                break 'gap;
            }
        }
    }

    // TurnCard (11..=18), HighCard (19..=26), SecondCard (27..=33) using distinct sorted ranks
    let mut u = [0u8; 4];
    let mut nu = 0usize;
    for &rk in &sr {
        if nu == 0 || u[nu - 1] != rk {
            u[nu] = rk;
            nu += 1;
        }
    }
    bits |= h2n_rank_bit_hi(turn_r, 11);
    bits |= h2n_rank_bit_hi(u[0], 19);
    if nu >= 2 {
        bits |= h2n_rank_bit_2nd(u[1], 27);
    }
    Some(bits)
}

#[inline]
fn match_h2n_turn_board_bits(bits: Option<u64>, mask: u64) -> bool {
    let Some(bits) = bits else { return false };
    if mask == 0 {
        return false;
    }
    const GROUPS: [u64; 8] = [
        0x0000_0000_000F, // pairing
        0x0000_0000_0070, // suits
        0x0000_0000_0180, // 4-card straight
        0x0000_0000_0200, // TurnIsAnOverCard
        0x0000_0000_0400, // AtLeast2CardsWith1Gap
        0x0000_0007_F800, // TurnCard (bits 11..=18)
        0x0000_07F8_0000, // HighCard (bits 19..=26)
        0x0003_F800_0000, // SecondCard (bits 27..=33)
    ];
    const KNOWN_MASK: u64 = 0x0000_0000_000F
        | 0x0000_0000_0070
        | 0x0000_0000_0180
        | 0x0000_0000_0200
        | 0x0000_0000_0400
        | 0x0000_0007_F800
        | 0x0000_07F8_0000
        | 0x0003_F800_0000;
    if (mask & !KNOWN_MASK) != 0 {
        return false;
    }
    for g in GROUPS {
        let req = mask & g;
        if req != 0 && (bits & req) == 0 {
            return false;
        }
    }
    true
}

#[allow(dead_code)]
fn eval_h2n_turn_board_mask(hand: &HandRec, mask: u64) -> bool {
    if mask == 0 {
        return false;
    }
    match_h2n_turn_board_bits(compute_h2n_turn_board_bits(hand), mask)
}

fn compute_h2n_river_board_bits(hand: &HandRec) -> Option<u64> {
    if hand.board_lens[0] < 5 {
        return None;
    }
    let cards = [
        Card(hand.boards[0]),
        Card(hand.boards[1]),
        Card(hand.boards[2]),
        Card(hand.boards[3]),
        Card(hand.boards[4]),
    ];
    if cards.iter().any(|c| !c.is_valid()) {
        return None;
    }
    let prev_max = cards[0]
        .rank()
        .max(cards[1].rank())
        .max(cards[2].rank())
        .max(cards[3].rank());
    let riv_r = cards[4].rank();
    let riv_s = cards[4].suit();

    let mut r_cnt = [0u8; 13];
    let mut s_cnt = [0u8; 4];
    let mut prev_s_cnt = [0u8; 4];
    let mut r_mask = 0u16;
    for (i, c) in cards.iter().enumerate() {
        let r = c.rank() as usize;
        let s = c.suit() as usize;
        r_cnt[r] += 1;
        r_mask |= 1u16 << r;
        s_cnt[s] += 1;
        if i < 4 {
            prev_s_cnt[s] += 1;
        }
    }
    let mut sr = [
        cards[0].rank(),
        cards[1].rank(),
        cards[2].rank(),
        cards[3].rank(),
        riv_r,
    ];
    sr.sort_unstable_by(|a, b| b.cmp(a));

    let mut bits = 0u64;
    let mut pairs_cnt = 0u8;
    let mut max_rc = 0u8;
    for &c in &r_cnt {
        if c == 2 {
            pairs_cnt += 1;
        }
        if c > max_rc {
            max_rc = c;
        }
    }
    if max_rc == 4 {
        bits |= 1 << 3; // xxxxy
    } else if max_rc == 3 && pairs_cnt == 1 {
        bits |= 1 << 2; // xxxyy
    } else if max_rc == 3 {
        bits |= 1 << 1; // xxxyz
    } else if pairs_cnt == 2 {
        bits |= 1 << 0; // xxyyz
    } else if pairs_cnt == 1 {
        bits |= 1 << 34; // xxyzw
    }

    let max_sc = *s_cnt.iter().max().unwrap_or(&0);
    if max_sc == 5 {
        bits |= 1 << 4; // FiveFlushCardOnBoard
    } else if max_sc == 4 {
        bits |= 1 << 5; // FourFlushCardsOnBoard
    }
    if prev_s_cnt[riv_s as usize] == 2 && s_cnt[riv_s as usize] == 3 {
        bits |= 1 << 6; // ThirdCardToFlush
    }

    // Straights on 5-card board (include wheel bit at 0 -> shifted mask with Ace at bit 0)
    let wmask: u16 = (r_mask << 1) | ((r_mask >> 12) & 1);
    let mut has_5 = false;
    let mut has_4_row = false;
    let mut has_4_in_5 = false;
    for lo in 0..=9u32 {
        let win5 = (wmask >> lo) & 0x1F;
        let pc = win5.count_ones();
        if pc == 5 {
            has_5 = true;
        } else if pc == 4 {
            has_4_in_5 = true;
        }
    }
    for lo in 0..=10u32 {
        if ((wmask >> lo) & 0x0F).count_ones() == 4 {
            has_4_row = true;
        }
    }
    if has_5 {
        bits |= 1 << 7; // StraightOnBoard
    } else if has_4_row {
        bits |= 1 << 33; // FourCardsInARow
    } else if has_4_in_5 {
        bits |= 1 << 8; // FourCardInRowWith1Gap
    }
    if riv_r > prev_max {
        bits |= 1 << 9; // RiverIsOvercard
    }

    let mut u = [0u8; 5];
    let mut nu = 0usize;
    for &rk in &sr {
        if nu == 0 || u[nu - 1] != rk {
            u[nu] = rk;
            nu += 1;
        }
    }
    bits |= h2n_rank_bit_hi(riv_r, 10);
    bits |= h2n_rank_bit_hi(u[0], 18);
    if nu >= 2 {
        bits |= h2n_rank_bit_2nd(u[1], 26);
    }

    Some(bits)
}

#[inline]
fn match_h2n_river_board_bits(bits: Option<u64>, mask: u64) -> bool {
    let Some(bits) = bits else { return false };
    if mask == 0 {
        return false;
    }
    const GROUPS: [u64; 8] = [
        0x0000_0004_0000_000F, // pairing
        0x0000_0000_0000_0070, // suits
        0x0000_0002_0000_0180, // straight texture
        0x0000_0000_0000_0200, // RiverIsOvercard
        0x0000_0000_0003_FC00, // RiverCard
        0x0000_0000_03FC_0000, // HighCard
        0x0000_0001_FC00_0000, // SecondCard
        0,
    ];
    const KNOWN_MASK: u64 = 0x0000_0004_0000_000F
        | 0x0000_0000_0000_0070
        | 0x0000_0002_0000_0180
        | 0x0000_0000_0000_0200
        | 0x0000_0000_0003_FC00
        | 0x0000_0000_03FC_0000
        | 0x0000_0001_FC00_0000;
    if (mask & !KNOWN_MASK) != 0 {
        return false;
    }
    for g in GROUPS {
        let req = mask & g;
        if req != 0 && (bits & req) == 0 {
            return false;
        }
    }
    true
}

#[allow(dead_code)]
fn eval_h2n_river_board_mask(hand: &HandRec, mask: u64) -> bool {
    if mask == 0 {
        return false;
    }
    match_h2n_river_board_bits(compute_h2n_river_board_bits(hand), mask)
}

/// Extract `(cat, p1, p2)` for board/7-card participation check matching `h2nmask.cjs::participates`.
#[inline]
fn extract_cat_and_pairs(cards: &[Card]) -> (u8, u8, u8, u32) {
    let mut cnt = [0u8; 13];
    for &c in cards {
        cnt[c.rank() as usize] += 1;
    }
    let sc = if cards.len() >= 5 {
        eval_cards(cards)
    } else {
        0
    };
    let cat = if cards.len() >= 5 {
        score_category(sc)
    } else {
        let mut max_c = 0u8;
        let mut pairs = 0u8;
        for &n in &cnt {
            if n > max_c {
                max_c = n;
            }
            if n == 2 {
                pairs += 1;
            }
        }
        match (max_c, pairs) {
            (4, _) => 7,
            (3, 1) => 6,
            (3, _) => 3,
            (2, 2) => 2,
            (2, _) => 1,
            _ => 0,
        }
    };
    let mut p1 = 0u8;
    let mut p2 = 0u8;
    if cat == 6 {
        // Full house: highest trips rank + highest remaining rank with count >= 2
        for r in (0..13u8).rev() {
            if cnt[r as usize] >= 3 {
                p1 = r;
                break;
            }
        }
        for r in (0..13u8).rev() {
            if r != p1 && cnt[r as usize] >= 2 {
                p2 = r;
                break;
            }
        }
    } else if cat == 2 {
        let mut found = 0u8;
        for r in (0..13u8).rev() {
            if cnt[r as usize] >= 2 {
                if found == 0 {
                    p1 = r;
                    found = 1;
                } else {
                    p2 = r;
                    break;
                }
            }
        }
    }
    (cat, p1, p2, sc)
}

/// Exact Hand2Note 3 `RelevantHandValue` evaluator verified against `h2nmask.cjs` & H2N3 PG.
/// Supports NLH (2 hole cards) and Omaha (PLO4 / PLO5 / PLO6 with exact 2-hole + 3-board rules).
fn eval_h2n_hand_mask(hand: &HandRec, player: &PlayerHandRec, street: Street, mask: u64) -> bool {
    if mask == 0 || player.hole_len < 2 {
        return false;
    }
    let need_board = match street {
        Street::Flop => 3usize,
        Street::Turn => 4usize,
        Street::River => 5usize,
        _ => return false,
    };
    if (hand.board_lens[0] as usize) < need_board {
        return false;
    }
    let mut board = [Card::NONE; 5];
    for i in 0..need_board {
        let c = Card(hand.boards[i]);
        if !c.is_valid() {
            return false;
        }
        board[i] = c;
    }
    let bslice = &board[..need_board];

    let game_type = GameType::from_u8(hand.game_type);
    let hlen = (player.hole_len as usize).min(6);
    let is_omaha = matches!(game_type, GameType::Plo4 | GameType::Plo5 | GameType::Plo6)
        || hlen >= 4;
    if is_omaha {
        return eval_h2n_hand_mask_omaha(bslice, player, game_type, mask);
    }

    let h0 = Card(player.hole_cards[0]);
    let h1 = Card(player.hole_cards[1]);
    if !h0.is_valid() || !h1.is_valid() {
        return false;
    }
    let mut all = [Card::NONE; 7];
    all[0] = h0;
    all[1] = h1;
    all[2..2 + need_board].copy_from_slice(bslice);
    let aslice = &all[..2 + need_board];

    let r0 = h0.rank();
    let r1 = h1.rank();
    let hi = r0.max(r1);
    let lo = r0.min(r1);
    let pocket = r0 == r1;

    let mut b_cnt = [0u8; 13];
    for &c in bslice {
        b_cnt[c.rank() as usize] += 1;
    }
    let mut uniq = [0u8; 5];
    let mut n_uniq = 0usize;
    for r in (0..13u8).rev() {
        if b_cnt[r as usize] > 0 {
            uniq[n_uniq] = r;
            n_uniq += 1;
        }
    }
    let u0 = uniq[0];
    let u1 = if n_uniq > 1 { uniq[1] } else { u0 };
    let b_min = uniq[n_uniq - 1];

    let (cat7, p1_7, p2_7, sc7) = extract_cat_and_pairs(aslice);
    let (cat_b, p1_b, p2_b, sc_b) = extract_cat_and_pairs(bslice);
    let exact_board_eq = need_board == 5 && sc7 == sc_b;
    let beats_board = if need_board == 5 {
        sc7 > sc_b
    } else {
        cat7 > cat_b || (cat7 == cat_b && (p1_7 > p1_b || (p1_7 == p1_b && p2_7 > p2_b)))
    };

    let participates = if exact_board_eq {
        false
    } else if cat7 != cat_b {
        cat7 > cat_b
    } else {
        match cat7 {
            4 | 5 | 8 => beats_board,
            6 | 2 => p1_7 != p1_b || p2_7 != p2_b,
            _ => false,
        }
    };

    // Exact H2N3 Air hierarchy (proven in `h2nmask.cjs::air` V.air='h2')
    let two_pair_both_hole = !pocket && b_cnt[r0 as usize] == 1 && b_cnt[r1 as usize] == 1;
    let is_air = if two_pair_both_hole {
        false
    } else if exact_board_eq {
        true
    } else if pocket {
        false
    } else {
        !participates
    };

    let mut bits = 0u64;
    if is_air {
        bits |= 1 << 0; // Air
        match hi {
            12 => bits |= 1 << 1, // AceHigh
            11 => bits |= 1 << 2, // KingHigh
            10 => bits |= 1 << 3, // QueenHigh
            _ => bits |= 1 << 4,  // JackHighOrLower
        }
        let overs = u8::from(r0 > u0) + u8::from(r1 > u0);
        match overs {
            2 => bits |= 1 << 5, // AirWithTwoOvercards
            1 => bits |= 1 << 6, // AirWithOneOvercard
            _ => bits |= 1 << 7, // AirWithNoOvercards
        }
    } else {
        // Non-air: check Weak (`LowPair = 1<<10`, `PocketLowPair = 1<<17`) per `h2nmask.cjs::weakAdd`
        let hero_sf = matches!(cat7, 4 | 5 | 8) && beats_board;
        if !hero_sf && (pocket || participates) {
            if !pocket {
                let hit0 = b_cnt[r0 as usize] > 0;
                let hit1 = b_cnt[r1 as usize] > 0;
                if !(hit0 && hit1) && (hit0 || hit1) {
                    let hr = if hit0 { r0 } else { r1 };
                    let kick = if hit0 { r1 } else { r0 };
                    if b_cnt[hr as usize] == 1 {
                        let uidx = uniq[..n_uniq]
                            .iter()
                            .position(|&x| x == hr)
                            .unwrap_or(0);
                        if uidx >= 2 || (hr <= 3 && hr != u0) {
                            bits |= 1 << 10; // LowPair
                        }
                        if uidx == 0 {
                            bits |= 1 << 8; // TopPair
                            if kick == 12 || (hr == 12 && kick == 11) {
                                bits |= 1 << 11; // TopPairTopKicker
                            } else if kick >= 10 {
                                bits |= 1 << 12; // TopPairSecondKicker
                            } else {
                                bits |= 1 << 13; // TopPairThirdOrLessKicker
                            }
                        } else if uidx == 1 {
                            bits |= 1 << 9; // MiddlePair
                            if kick == 12 || (u0 == 12 && kick == 11) {
                                bits |= 1 << 14; // MiddlePairTopKicker
                            }
                        }
                    } else if b_cnt[hr as usize] == 2 {
                        bits |= 1 << 34; // Trips
                    }
                } else if hit0 && hit1 {
                    bits |= 1 << 18; // TwoPairs
                }
            } else if b_cnt[r0 as usize] == 0 {
                // Pocket pair not hitting board
                if r0 > u0 {
                    bits |= 1 << 15; // OverPair
                } else if (r0 <= 3 && r0 < u0) || r0 < b_min || r0 < u1 {
                    bits |= 1 << 17; // PocketLowPair
                } else {
                    bits |= 1 << 16; // PocketMiddlePair
                }
            } else {
                bits |= 1 << 35; // Set
            }
        }
        if cat7 == 4 && beats_board {
            bits |= 1 << 19; // Straight
        } else if cat7 == 5 && beats_board {
            bits |= 1 << 20; // Flush
        } else if cat7 >= 6 && beats_board {
            bits |= 1 << 21; // FullHouseOrQuads
        }
    }

    // Draw bits only if requested (fast skip when mask only checks made/air/weak bits!)
    if (mask & 0x0010_1FC0_0000) != 0 {
        if let Some(f) = classify_hand(&[h0, h1], bslice) {
            if f.fd {
                bits |= 1 << 24; // FlushDraw
                if f.nut_fd {
                    bits |= 1 << 26; // AceHighFlushDraw
                }
            }
            if f.straight_ranks >= 2 {
                bits |= 1 << 25; // StraightDraw
            } else if f.straight_ranks == 1 {
                bits |= 1 << 27; // Gutshot
            }
            if f.bdfd {
                bits |= 1 << 28; // BackdoorFlushDraw
            }
            if f.fd && f.straight_ranks >= 1 {
                if is_air {
                    bits |= 1 << 23; // ComboDrawWithoutPair
                } else {
                    bits |= 1 << 22; // ComboDrawWithPair
                }
            }
        }
    }

    // Also set AceHigh (bit 1) whenever hero holds Ace in hole if mask tests AceHigh standalone alongside Air
    if hi == 12 {
        // Note: `AirKx` is `Air (1) AND_NOT AceHigh (2)` -> for Air hands `bit 1` is already set iff `hi == 12`.
        let _ = lo;
    }

    (bits & mask) != 0
}

/// Exact Hand2Note 3 `RelevantHandValue` evaluator for Omaha (PLO4 / PLO5 / PLO6).
/// Enforces exact `2 hole + 3 board` evaluation across all 4..=6 hole cards.
fn eval_h2n_hand_mask_omaha(
    bslice: &[Card],
    player: &PlayerHandRec,
    game_type: GameType,
    mask: u64,
) -> bool {
    let hlen = (player.hole_len as usize).min(6);
    let min_hole = (game_type.hole_card_count() as usize).max(4);
    if hlen < min_hole {
        return false;
    }

    let mut hole = [Card::NONE; 6];
    for i in 0..hlen {
        let c = Card(player.hole_cards[i]);
        if !c.is_valid() {
            return false;
        }
        hole[i] = c;
    }
    let hslice = &hole[..hlen];

    let Ok((sc, best_pair, best_board)) = eval_omaha_best_combo(hslice, bslice) else {
        return false;
    };
    let cat = score_category(sc);
    let made = classify_omaha_made(best_pair, best_board, cat);

    let mut b_cnt = [0u8; 13];
    for &c in bslice {
        b_cnt[c.rank() as usize] += 1;
    }
    let mut uniq = [0u8; 5];
    let mut n_uniq = 0usize;
    for r in (0..13u8).rev() {
        if b_cnt[r as usize] > 0 {
            uniq[n_uniq] = r;
            n_uniq += 1;
        }
    }
    let u0 = uniq[0];
    let u1 = if n_uniq > 1 { uniq[1] } else { u0 };
    let b_min = uniq[n_uniq - 1];

    let is_air = made == OmahaMade::Air;
    let mut bits = 0u64;

    match made {
        OmahaMade::Air => {
            bits |= 1 << 0; // Air
            let hi = hslice.iter().map(|c| c.rank()).max().unwrap_or(0);
            match hi {
                12 => bits |= 1 << 1, // AceHigh
                11 => bits |= 1 << 2, // KingHigh
                10 => bits |= 1 << 3, // QueenHigh
                _ => bits |= 1 << 4,  // JackHighOrLower
            }
            let overs = hslice.iter().filter(|c| c.rank() > u0).count().min(2);
            match overs {
                2 => bits |= 1 << 5, // AirWithTwoOvercards
                1 => bits |= 1 << 6, // AirWithOneOvercard
                _ => bits |= 1 << 7, // AirWithNoOvercards
            }
        }
        OmahaMade::BoardHitPair {
            pair_rank: hr,
            kicker: kick,
        } => {
            let uidx = uniq[..n_uniq]
                .iter()
                .position(|&x| x == hr)
                .unwrap_or(0);
            if uidx >= 2 || (hr <= 3 && hr != u0) {
                bits |= 1 << 10; // LowPair
            }
            if uidx == 0 {
                bits |= 1 << 8; // TopPair
                if kick == 12 || (hr == 12 && kick == 11) {
                    bits |= 1 << 11; // TopPairTopKicker
                } else if kick >= 10 {
                    bits |= 1 << 12; // TopPairSecondKicker
                } else {
                    bits |= 1 << 13; // TopPairThirdOrLessKicker
                }
            } else if uidx == 1 {
                bits |= 1 << 9; // MiddlePair
                if kick == 12 || (u0 == 12 && kick == 11) {
                    bits |= 1 << 14; // MiddlePairTopKicker
                }
            }
        }
        OmahaMade::PocketPair(pr) => {
            if pr > u0 {
                bits |= 1 << 15; // OverPair
            } else if (pr <= 3 && pr < u0) || pr < b_min || pr < u1 {
                bits |= 1 << 17; // PocketLowPair
            } else {
                bits |= 1 << 16; // PocketMiddlePair
            }
        }
        OmahaMade::TwoPair => bits |= 1 << 18,       // TwoPairs
        OmahaMade::Trips => bits |= 1 << 34,         // Trips
        OmahaMade::Set => bits |= 1 << 35,           // Set
        OmahaMade::Straight => bits |= 1 << 19,      // Straight
        OmahaMade::Flush => bits |= 1 << 20,         // Flush
        OmahaMade::FullHousePlus => bits |= 1 << 21, // FullHouseOrQuads
    }

    // Draw bits only if requested and on flop/turn (bits 22..=28).
    const DRAW_BITS_MASK: u64 = 0x7Fu64 << 22;
    if bslice.len() < 5 && (mask & DRAW_BITS_MASK) != 0 {
        let (fd, nut_fd, bdfd, straight_ranks) = omaha_draws(hslice, bslice, cat);
        if fd {
            bits |= 1 << 24; // FlushDraw
            if nut_fd {
                bits |= 1 << 26; // AceHighFlushDraw
            }
        }
        if straight_ranks >= 2 {
            bits |= 1 << 25; // StraightDraw
        } else if straight_ranks == 1 {
            bits |= 1 << 27; // Gutshot
        }
        if bdfd {
            bits |= 1 << 28; // BackdoorFlushDraw
        }
        if fd && straight_ranks >= 1 {
            if is_air {
                bits |= 1 << 23; // ComboDrawWithoutPair
            } else {
                bits |= 1 << 22; // ComboDrawWithPair
            }
        }
    }

    (bits & mask) != 0
}

// ============================================================================
// Plain & Expression Stat Definitions
// ============================================================================

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum StatValueMode {
    /// Percentage `100.0 * actions / opps` (`None` when `opps == 0`).
    Frequency,
    /// Mean of a numeric field across opportunities, scaled by `scale` (e.g. `100.0` for bb/100).
    Mean { field: NumericField, scale: f64 },
    /// Raw count (`actions as f64`, `None` if `opps == 0`).
    Count,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlainStatDef {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub group: String,
    pub scope: StatScope,
    pub opp: Pred,
    pub act: Pred,
    pub value_mode: StatValueMode,
    /// If `false` (default), counts only the FIRST decision per hand matching `opp` (matches `hh888`).
    /// If `true`, counts every matching decision (e.g., `AFQ`).
    #[serde(default)]
    pub every_decision: bool,
    /// Optional per-stat filter applied on top of the global query filter.
    #[serde(default)]
    pub filter: Option<QueryFilter>,
}

impl PlainStatDef {
    pub fn freq(
        id: impl Into<String>,
        scope: StatScope,
        opp: Pred,
        act: Pred,
        desc: impl Into<String>,
    ) -> Self {
        let id_s = id.into();
        Self {
            label: id_s.clone(),
            id: id_s,
            description: desc.into(),
            group: String::new(),
            scope,
            opp,
            act,
            value_mode: StatValueMode::Frequency,
            every_decision: false,
            filter: None,
        }
    }

    pub fn mean(
        id: impl Into<String>,
        scope: StatScope,
        opp: Pred,
        field: NumericField,
        scale: f64,
        desc: impl Into<String>,
    ) -> Self {
        let id_s = id.into();
        Self {
            label: id_s.clone(),
            id: id_s,
            description: desc.into(),
            group: String::new(),
            scope,
            opp,
            act: Pred::True,
            value_mode: StatValueMode::Mean { field, scale },
            every_decision: false,
            filter: None,
        }
    }

    pub fn count(
        id: impl Into<String>,
        scope: StatScope,
        opp: Pred,
        desc: impl Into<String>,
    ) -> Self {
        let id_s = id.into();
        Self {
            label: id_s.clone(),
            id: id_s,
            description: desc.into(),
            group: String::new(),
            scope,
            opp,
            act: Pred::True,
            value_mode: StatValueMode::Count,
            every_decision: false,
            filter: None,
        }
    }

    pub fn with_group(mut self, group: impl Into<String>) -> Self {
        self.group = group.into();
        self
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    pub fn with_every(mut self, every: bool) -> Self {
        self.every_decision = every;
        self
    }

    pub fn with_filter(mut self, filter: QueryFilter) -> Self {
        self.filter = Some(filter);
        self
    }
}

// ============================================================================
// Full Expression Stat Engine (case-insensitive, unrounded intermediates!)
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum EvScopeArg {
    HandTotal,
    Node,
    Street(Street),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ExprAst {
    Const(f64),
    NoData,
    Value(String),
    Cases(String),
    Opps(String),
    EvTotalNetBb {
        stat_id: String,
        scope: EvScopeArg,
    },
    EvFromNodeBb(String),
    AmountWon(String),
    AmountWonCurrency(String),
    WonAnyPotCases(String),
    WentToSdCases(String),
    WonAtSdCases(String),
    LostAtSdCases(String),
    IsNoData(Box<ExprAst>),
    HasData(Box<ExprAst>),
    Neg(Box<ExprAst>),
    Not(Box<ExprAst>),
    Abs(Box<ExprAst>),
    Sqrt(Box<ExprAst>),
    Pow(Box<ExprAst>, Box<ExprAst>),
    BinArith {
        op: ExprBinOp,
        lhs: Box<ExprAst>,
        rhs: Box<ExprAst>,
    },
    Cmp {
        op: CmpOp,
        lhs: Box<ExprAst>,
        rhs: Box<ExprAst>,
    },
    And(Box<ExprAst>, Box<ExprAst>),
    Or(Box<ExprAst>, Box<ExprAst>),
    Min(Vec<ExprAst>),
    Max(Vec<ExprAst>),
    ArgMinIndex(Vec<ExprAst>),
    ArgMaxIndex(Vec<ExprAst>),
    Coalesce(Vec<ExprAst>),
    If {
        cond: Box<ExprAst>,
        then_branch: Box<ExprAst>,
        else_branch: Box<ExprAst>,
    },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ExprBinOp {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExpressionStatDef {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub group: String,
    pub formula: String,
    #[serde(skip)]
    cached_ast: Option<ExprAst>,
}

impl ExpressionStatDef {
    pub fn parse(id: impl Into<String>, formula: impl Into<String>) -> Result<Self> {
        let id_s = id.into();
        let f_s = formula.into();
        let ast = parse_expression(&f_s)?;
        Ok(Self {
            label: id_s.clone(),
            id: id_s,
            description: String::new(),
            group: String::new(),
            formula: f_s,
            cached_ast: Some(ast),
        })
    }

    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = desc.into();
        self
    }

    pub fn with_group(mut self, group: impl Into<String>) -> Self {
        self.group = group.into();
        self
    }

    pub fn ast(&self) -> Result<ExprAst> {
        if let Some(a) = &self.cached_ast {
            Ok(a.clone())
        } else {
            parse_expression(&self.formula)
        }
    }

    pub fn referenced_stat_ids(&self) -> Result<Vec<String>> {
        let ast = self.ast()?;
        let mut out = Vec::new();
        collect_expr_refs(&ast, &mut out);
        Ok(out)
    }
}

fn collect_expr_refs(ast: &ExprAst, out: &mut Vec<String>) {
    match ast {
        ExprAst::Value(s)
        | ExprAst::Cases(s)
        | ExprAst::Opps(s)
        | ExprAst::EvTotalNetBb { stat_id: s, .. }
        | ExprAst::EvFromNodeBb(s)
        | ExprAst::AmountWon(s)
        | ExprAst::AmountWonCurrency(s)
        | ExprAst::WonAnyPotCases(s)
        | ExprAst::WentToSdCases(s)
        | ExprAst::WonAtSdCases(s)
        | ExprAst::LostAtSdCases(s) => {
            if !out.iter().any(|x| x.eq_ignore_ascii_case(s)) {
                out.push(s.clone());
            }
        }
        ExprAst::Const(_) | ExprAst::NoData => {}
        ExprAst::IsNoData(a)
        | ExprAst::HasData(a)
        | ExprAst::Neg(a)
        | ExprAst::Not(a)
        | ExprAst::Abs(a)
        | ExprAst::Sqrt(a) => collect_expr_refs(a, out),
        ExprAst::Pow(a, b)
        | ExprAst::BinArith { lhs: a, rhs: b, .. }
        | ExprAst::Cmp { lhs: a, rhs: b, .. }
        | ExprAst::And(a, b)
        | ExprAst::Or(a, b) => {
            collect_expr_refs(a, out);
            collect_expr_refs(b, out);
        }
        ExprAst::Min(v)
        | ExprAst::Max(v)
        | ExprAst::ArgMinIndex(v)
        | ExprAst::ArgMaxIndex(v)
        | ExprAst::Coalesce(v) => {
            for e in v {
                collect_expr_refs(e, out);
            }
        }
        ExprAst::If {
            cond,
            then_branch,
            else_branch,
        } => {
            collect_expr_refs(cond, out);
            collect_expr_refs(then_branch, out);
            collect_expr_refs(else_branch, out);
        }
    }
}

pub fn parse_expression(src: &str) -> Result<ExprAst> {
    let mut p = ExprParser { src, pos: 0 };
    let ast = p.parse_or()?;
    p.skip_ws();
    if !p.is_eof() {
        return Err(StatsError::ParseError(format!(
            "unexpected trailing token '{}' in expression '{src}'",
            p.rest()
        )));
    }
    Ok(ast)
}

struct ExprParser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> ExprParser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }
    fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }
    fn skip_ws(&mut self) {
        while let Some(b) = self.src.as_bytes().get(self.pos) {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }
    fn eat(&mut self, lit: &str) -> bool {
        self.skip_ws();
        if self.rest().starts_with(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }
    fn eat_kw_ci(&mut self, kw: &str) -> bool {
        self.skip_ws();
        let rest = self.rest();
        if rest.len() >= kw.len() && rest[..kw.len()].eq_ignore_ascii_case(kw) {
            let next_b = rest.as_bytes().get(kw.len()).copied();
            if next_b.is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_') {
                self.pos += kw.len();
                return true;
            }
        }
        false
    }

    fn parse_or(&mut self) -> Result<ExprAst> {
        let mut lhs = self.parse_and()?;
        loop {
            if self.eat("||") || self.eat_kw_ci("or") {
                let rhs = self.parse_and()?;
                lhs = ExprAst::Or(Box::new(lhs), Box::new(rhs));
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<ExprAst> {
        let mut lhs = self.parse_cmp()?;
        loop {
            if self.eat("&&") || self.eat_kw_ci("and") {
                let rhs = self.parse_cmp()?;
                lhs = ExprAst::And(Box::new(lhs), Box::new(rhs));
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_cmp(&mut self) -> Result<ExprAst> {
        let lhs = self.parse_add_sub()?;
        self.skip_ws();
        let op = if self.eat("<=") {
            Some(CmpOp::Le)
        } else if self.eat(">=") {
            Some(CmpOp::Ge)
        } else if self.eat("==") {
            Some(CmpOp::Eq)
        } else if self.eat("!=") || self.eat("<>") {
            Some(CmpOp::Ne)
        } else if self.eat("<") {
            Some(CmpOp::Lt)
        } else if self.eat(">") {
            Some(CmpOp::Gt)
        } else if self.eat("=") {
            Some(CmpOp::Eq)
        } else {
            None
        };
        if let Some(op) = op {
            let rhs = self.parse_add_sub()?;
            Ok(ExprAst::Cmp {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            })
        } else {
            Ok(lhs)
        }
    }

    fn parse_add_sub(&mut self) -> Result<ExprAst> {
        let mut lhs = self.parse_mul_div()?;
        loop {
            if self.eat("+") {
                let rhs = self.parse_mul_div()?;
                lhs = ExprAst::BinArith {
                    op: ExprBinOp::Add,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            } else if self.eat("-") {
                let rhs = self.parse_mul_div()?;
                lhs = ExprAst::BinArith {
                    op: ExprBinOp::Sub,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_mul_div(&mut self) -> Result<ExprAst> {
        let mut lhs = self.parse_unary()?;
        loop {
            if self.eat("*") {
                let rhs = self.parse_unary()?;
                lhs = ExprAst::BinArith {
                    op: ExprBinOp::Mul,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            } else if self.eat("/") {
                let rhs = self.parse_unary()?;
                lhs = ExprAst::BinArith {
                    op: ExprBinOp::Div,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<ExprAst> {
        self.skip_ws();
        if self.eat("-") {
            return Ok(ExprAst::Neg(Box::new(self.parse_unary()?)));
        }
        if self.eat("+") {
            return self.parse_unary();
        }
        if self.eat("!") || self.eat_kw_ci("not") {
            return Ok(ExprAst::Not(Box::new(self.parse_unary()?)));
        }
        self.parse_primary()
    }

    /// Parse a stat ID argument inside `Value(...)`, `Cases(...)`, etc., preserving dots, spaces,
    /// `$`, `-`, `/`, `%`, and stripping optional matching quotes.
    fn parse_stat_id_arg(&mut self) -> Result<String> {
        self.skip_ws();
        if self.is_eof() {
            return Err(StatsError::ParseError("expected stat id argument".into()));
        }
        let first = self.src.as_bytes()[self.pos];
        if first == b'"' || first == b'\'' {
            return self.parse_quoted_string();
        }
        let start = self.pos;
        let mut depth = 0usize;
        while self.pos < self.src.len() {
            let b = self.src.as_bytes()[self.pos];
            match b {
                b'(' => depth += 1,
                b')' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                b',' if depth == 0 => break,
                _ => {}
            }
            self.pos += 1;
        }
        let raw = self.src[start..self.pos].trim();
        if raw.is_empty() {
            return Err(StatsError::ParseError("empty stat id argument".into()));
        }
        Ok(raw.to_string())
    }

    fn parse_quoted_string(&mut self) -> Result<String> {
        self.skip_ws();
        let bytes = self.src.as_bytes();
        let quote = bytes[self.pos];
        self.pos += 1;
        let mut out = String::new();
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if b == b'\\' && self.pos + 1 < bytes.len() {
                self.pos += 1;
                out.push(bytes[self.pos] as char);
                self.pos += 1;
                continue;
            }
            if b == quote {
                self.pos += 1;
                return Ok(out);
            }
            let ch = self.src[self.pos..].chars().next().unwrap();
            out.push(ch);
            self.pos += ch.len_utf8();
        }
        Err(StatsError::ParseError("unterminated quoted string".into()))
    }

    fn parse_expr_arg_list(&mut self) -> Result<Vec<ExprAst>> {
        let mut args = Vec::new();
        self.skip_ws();
        if self.eat(")") {
            return Ok(args);
        }
        loop {
            args.push(self.parse_or()?);
            if self.eat(",") {
                continue;
            }
            if self.eat(")") {
                break;
            }
            return Err(StatsError::ParseError(format!(
                "expected ',' or ')' in function call near '{}'",
                self.rest()
            )));
        }
        Ok(args)
    }

    fn parse_primary(&mut self) -> Result<ExprAst> {
        self.skip_ws();
        if self.eat("(") {
            let e = self.parse_or()?;
            if !self.eat(")") {
                return Err(StatsError::ParseError("missing ')' in expression".into()));
            }
            return Ok(e);
        }
        let bytes = self.src.as_bytes();
        if self.pos < bytes.len() && (bytes[self.pos].is_ascii_digit() || bytes[self.pos] == b'.')
        {
            let start = self.pos;
            while self.pos < bytes.len()
                && (bytes[self.pos].is_ascii_digit()
                    || bytes[self.pos] == b'.'
                    || bytes[self.pos] == b'e'
                    || bytes[self.pos] == b'E'
                    || ((bytes[self.pos] == b'+' || bytes[self.pos] == b'-')
                        && self.pos > start
                        && (bytes[self.pos - 1] == b'e' || bytes[self.pos - 1] == b'E')))
            {
                self.pos += 1;
            }
            let num: f64 = self.src[start..self.pos].parse().map_err(|_| {
                StatsError::ParseError(format!("invalid float '{}'", &self.src[start..self.pos]))
            })?;
            return Ok(ExprAst::Const(num));
        }

        // Identifier / function call
        let start = self.pos;
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(StatsError::ParseError(format!(
                "unexpected token '{}' in expression",
                self.rest()
            )));
        }
        let ident = &self.src[start..self.pos];
        let lower = ident.to_ascii_lowercase();

        self.skip_ws();
        if self.eat("(") {
            match lower.as_str() {
                "value" => {
                    let sid = self.parse_stat_id_arg()?;
                    if !self.eat(")") {
                        return Err(StatsError::ParseError("expected ')' after Value(...)".into()));
                    }
                    return Ok(ExprAst::Value(sid));
                }
                "cases" => {
                    let sid = self.parse_stat_id_arg()?;
                    if !self.eat(")") {
                        return Err(StatsError::ParseError("expected ')' after Cases(...)".into()));
                    }
                    return Ok(ExprAst::Cases(sid));
                }
                "opps" | "opportunities" => {
                    let sid = self.parse_stat_id_arg()?;
                    if !self.eat(")") {
                        return Err(StatsError::ParseError("expected ')' after Opps(...)".into()));
                    }
                    return Ok(ExprAst::Opps(sid));
                }
                "evtotalnetbb" => {
                    let sid = self.parse_stat_id_arg()?;
                    let scope = if self.eat(",") {
                        let raw_sc = self.parse_stat_id_arg()?;
                        match raw_sc.trim().to_ascii_lowercase().as_str() {
                            "hand" | "total" | "all" => EvScopeArg::HandTotal,
                            "node" | "decision" => EvScopeArg::Node,
                            "pre" | "preflop" => EvScopeArg::Street(Street::Preflop),
                            "flop" => EvScopeArg::Street(Street::Flop),
                            "turn" => EvScopeArg::Street(Street::Turn),
                            "river" => EvScopeArg::Street(Street::River),
                            other => {
                                return Err(StatsError::ParseError(format!(
                                    "unknown EVTotalNetBB scope '{other}'"
                                )));
                            }
                        }
                    } else {
                        EvScopeArg::HandTotal
                    };
                    if !self.eat(")") {
                        return Err(StatsError::ParseError(
                            "expected ')' after EVTotalNetBB(...)".into(),
                        ));
                    }
                    return Ok(ExprAst::EvTotalNetBb {
                        stat_id: sid,
                        scope,
                    });
                }
                "evfromnodebb" => {
                    let sid = self.parse_stat_id_arg()?;
                    if !self.eat(")") {
                        return Err(StatsError::ParseError(
                            "expected ')' after EVFromNodeBB(...)".into(),
                        ));
                    }
                    return Ok(ExprAst::EvFromNodeBb(sid));
                }
                "amountwon" => {
                    let sid = self.parse_stat_id_arg()?;
                    if !self.eat(")") {
                        return Err(StatsError::ParseError(
                            "expected ')' after AmountWon(...)".into(),
                        ));
                    }
                    return Ok(ExprAst::AmountWon(sid));
                }
                "amountwoncurrency" => {
                    let sid = self.parse_stat_id_arg()?;
                    if !self.eat(")") {
                        return Err(StatsError::ParseError(
                            "expected ')' after AmountWonCurrency(...)".into(),
                        ));
                    }
                    return Ok(ExprAst::AmountWonCurrency(sid));
                }
                "wonanypotcases" | "wonhandcases" => {
                    let sid = self.parse_stat_id_arg()?;
                    if !self.eat(")") {
                        return Err(StatsError::ParseError(
                            "expected ')' after WonAnyPotCases(...)".into(),
                        ));
                    }
                    return Ok(ExprAst::WonAnyPotCases(sid));
                }
                "wenttosdcases" | "wenttoshowdowncases" => {
                    let sid = self.parse_stat_id_arg()?;
                    if !self.eat(")") {
                        return Err(StatsError::ParseError(
                            "expected ')' after WentToSDCases(...)".into(),
                        ));
                    }
                    return Ok(ExprAst::WentToSdCases(sid));
                }
                "wonatsdcases" | "wonhandatsdcases" | "wonshowdowncases" => {
                    let sid = self.parse_stat_id_arg()?;
                    if !self.eat(")") {
                        return Err(StatsError::ParseError(
                            "expected ')' after WonAtSDCases(...)".into(),
                        ));
                    }
                    return Ok(ExprAst::WonAtSdCases(sid));
                }
                "lostatsdcases" | "losthandatsdcases" => {
                    let sid = self.parse_stat_id_arg()?;
                    if !self.eat(")") {
                        return Err(StatsError::ParseError(
                            "expected ')' after LostAtSDCases(...)".into(),
                        ));
                    }
                    return Ok(ExprAst::LostAtSdCases(sid));
                }
                "if" => {
                    let mut args = self.parse_expr_arg_list()?;
                    if args.len() != 3 {
                        return Err(StatsError::ParseError(format!(
                            "if() expects 3 arguments, got {}",
                            args.len()
                        )));
                    }
                    let else_b = args.pop().unwrap();
                    let then_b = args.pop().unwrap();
                    let cond = args.pop().unwrap();
                    return Ok(ExprAst::If {
                        cond: Box::new(cond),
                        then_branch: Box::new(then_b),
                        else_branch: Box::new(else_b),
                    });
                }
                "min" => {
                    let args = self.parse_expr_arg_list()?;
                    if args.is_empty() {
                        return Err(StatsError::ParseError("min() needs >= 1 arg".into()));
                    }
                    return Ok(ExprAst::Min(args));
                }
                "max" => {
                    let args = self.parse_expr_arg_list()?;
                    if args.is_empty() {
                        return Err(StatsError::ParseError("max() needs >= 1 arg".into()));
                    }
                    return Ok(ExprAst::Max(args));
                }
                "argminindex" => {
                    let args = self.parse_expr_arg_list()?;
                    if args.is_empty() {
                        return Err(StatsError::ParseError("ArgMinIndex() needs >= 1 arg".into()));
                    }
                    return Ok(ExprAst::ArgMinIndex(args));
                }
                "argmaxindex" => {
                    let args = self.parse_expr_arg_list()?;
                    if args.is_empty() {
                        return Err(StatsError::ParseError("ArgMaxIndex() needs >= 1 arg".into()));
                    }
                    return Ok(ExprAst::ArgMaxIndex(args));
                }
                "coalesce" => {
                    let args = self.parse_expr_arg_list()?;
                    if args.is_empty() {
                        return Err(StatsError::ParseError("coalesce() needs >= 1 arg".into()));
                    }
                    return Ok(ExprAst::Coalesce(args));
                }
                "abs" => {
                    let mut args = self.parse_expr_arg_list()?;
                    if args.len() != 1 {
                        return Err(StatsError::ParseError("abs() expects 1 argument".into()));
                    }
                    return Ok(ExprAst::Abs(Box::new(args.pop().unwrap())));
                }
                "sqrt" => {
                    let mut args = self.parse_expr_arg_list()?;
                    if args.len() != 1 {
                        return Err(StatsError::ParseError("sqrt() expects 1 argument".into()));
                    }
                    return Ok(ExprAst::Sqrt(Box::new(args.pop().unwrap())));
                }
                "pow" => {
                    let mut args = self.parse_expr_arg_list()?;
                    if args.len() != 2 {
                        return Err(StatsError::ParseError("pow() expects 2 arguments".into()));
                    }
                    let b = args.pop().unwrap();
                    let a = args.pop().unwrap();
                    return Ok(ExprAst::Pow(Box::new(a), Box::new(b)));
                }
                "is_no_data" | "isnodata" => {
                    let mut args = self.parse_expr_arg_list()?;
                    if args.len() != 1 {
                        return Err(StatsError::ParseError("is_no_data() expects 1 arg".into()));
                    }
                    return Ok(ExprAst::IsNoData(Box::new(args.pop().unwrap())));
                }
                "has_data" | "hasdata" => {
                    let mut args = self.parse_expr_arg_list()?;
                    if args.len() != 1 {
                        return Err(StatsError::ParseError("has_data() expects 1 arg".into()));
                    }
                    return Ok(ExprAst::HasData(Box::new(args.pop().unwrap())));
                }
                _ => {
                    return Err(StatsError::ParseError(format!(
                        "unknown expression function '{ident}'"
                    )));
                }
            }
        }

        match lower.as_str() {
            "true" => Ok(ExprAst::Const(1.0)),
            "false" => Ok(ExprAst::Const(0.0)),
            "no_data" | "null" | "none" => Ok(ExprAst::NoData),
            _ => Err(StatsError::ParseError(format!(
                "unexpected bare identifier '{ident}' (use Value({ident}) for stat values)"
            ))),
        }
    }
}

// ============================================================================
// Honest Raw Accumulators & Results
// ============================================================================

#[derive(Copy, Clone, Debug, Default)]
pub struct StatAccumulator {
    pub actions: u64,
    pub opps: u64,
    pub value_sum: f64,
    pub net_bb_total: f64,
    pub ev_net_bb_total: f64,
    pub ev_from_node_bb_total: f64,
    pub ev_from_street_bb_total: [f64; 4],
    pub net_from_node_bb_total: f64,
    pub net_currency_total: f64,
    pub ev_currency_total: f64,
    pub won_any_pot_cases: u64,
    pub went_to_sd_cases: u64,
    pub won_at_sd_cases: u64,
    pub lost_at_sd_cases: u64,
}

impl StatAccumulator {
    #[inline]
    pub fn merge(&mut self, other: &Self) {
        self.actions += other.actions;
        self.opps += other.opps;
        self.value_sum += other.value_sum;
        self.net_bb_total += other.net_bb_total;
        self.ev_net_bb_total += other.ev_net_bb_total;
        self.ev_from_node_bb_total += other.ev_from_node_bb_total;
        for i in 0..4 {
            self.ev_from_street_bb_total[i] += other.ev_from_street_bb_total[i];
        }
        self.net_from_node_bb_total += other.net_from_node_bb_total;
        self.net_currency_total += other.net_currency_total;
        self.ev_currency_total += other.ev_currency_total;
        self.won_any_pot_cases += other.won_any_pot_cases;
        self.went_to_sd_cases += other.went_to_sd_cases;
        self.won_at_sd_cases += other.won_at_sd_cases;
        self.lost_at_sd_cases += other.lost_at_sd_cases;
    }

    pub fn into_result(self, def: &PlainStatDef) -> StatResult {
        let (pct, value) = match def.value_mode {
            StatValueMode::Frequency => {
                let p = if self.opps > 0 {
                    Some((self.actions as f64) * 100.0 / (self.opps as f64))
                } else {
                    None
                };
                (p, p)
            }
            StatValueMode::Mean { scale, .. } => {
                let v = if self.opps > 0 {
                    Some((self.value_sum / (self.opps as f64)) * scale)
                } else {
                    None
                };
                (None, v)
            }
            StatValueMode::Count => {
                let v = if self.opps > 0 {
                    Some(self.actions as f64)
                } else {
                    None
                };
                (None, v)
            }
        };

        StatResult {
            id: def.id.clone(),
            actions: self.actions,
            opps: self.opps,
            pct,
            value,
            ev_net_bb_total: self.ev_net_bb_total,
            ev_from_node_bb_total: self.ev_from_node_bb_total,
            ev_from_street_bb_total: self.ev_from_street_bb_total,
            net_bb_total: self.net_bb_total,
            net_from_node_bb_total: self.net_from_node_bb_total,
            net_currency_total: self.net_currency_total,
            ev_currency_total: self.ev_currency_total,
            won_any_pot_cases: self.won_any_pot_cases,
            went_to_sd_cases: self.went_to_sd_cases,
            won_at_sd_cases: self.won_at_sd_cases,
            lost_at_sd_cases: self.lost_at_sd_cases,
        }
    }
}

/// 56-byte (single cache line) core stat accumulator for popup evaluations that do not read
/// street-level EV, currency totals, or showdown case counters.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct CoreStatAcc {
    pub actions: u64,
    pub opps: u64,
    pub value_sum: f64,
    pub net_bb_total: f64,
    pub ev_net_bb_total: f64,
    pub ev_from_node_bb_total: f64,
    pub net_from_node_bb_total: f64,
}

/// 16-byte ultra-compact accumulator (`actions`, `opps`) for pure frequency/count popup evaluations
/// where no stat is `Mean` and no requested expression reads EV, winrate, currency, or SD counters.
#[allow(dead_code)]
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct CountsOnlyAcc {
    pub actions: u64,
    pub opps: u64,
}

pub(crate) trait StatAccSink: Copy + Default + Send {
    const NEEDS_EXTENDED: bool;
    const NEEDS_EV: bool;
    fn add_opps(&mut self, n: u64);
    fn add_value(&mut self, v: f64);
    #[allow(clippy::too_many_arguments)]
    fn record_action(
        &mut self,
        net_bb: f64,
        ev_net_bb: f64,
        ev_node_bb: f64,
        net_node_bb: f64,
        st_ev: &[f64; 4],
        net_cur: f64,
        ev_cur: f64,
        won_any: u64,
        went_sd: u64,
        won_sd: u64,
        lost_sd: u64,
    );
    fn merge_from(&mut self, other: &Self);
    fn into_stat_result(self, def: &PlainStatDef) -> StatResult;
}

impl StatAccSink for StatAccumulator {
    const NEEDS_EXTENDED: bool = true;
    const NEEDS_EV: bool = true;

    #[inline(always)]
    fn add_opps(&mut self, n: u64) {
        self.opps += n;
    }

    #[inline(always)]
    fn add_value(&mut self, v: f64) {
        self.value_sum += v;
    }

    #[inline(always)]
    fn record_action(
        &mut self,
        net_bb: f64,
        ev_net_bb: f64,
        ev_node_bb: f64,
        net_node_bb: f64,
        st_ev: &[f64; 4],
        net_cur: f64,
        ev_cur: f64,
        won_any: u64,
        went_sd: u64,
        won_sd: u64,
        lost_sd: u64,
    ) {
        self.actions += 1;
        self.net_bb_total += net_bb;
        self.ev_net_bb_total += ev_net_bb;
        self.ev_from_node_bb_total += ev_node_bb;
        self.net_from_node_bb_total += net_node_bb;
        for k in 0..4 {
            self.ev_from_street_bb_total[k] += st_ev[k];
        }
        self.net_currency_total += net_cur;
        self.ev_currency_total += ev_cur;
        self.won_any_pot_cases += won_any;
        self.went_to_sd_cases += went_sd;
        self.won_at_sd_cases += won_sd;
        self.lost_at_sd_cases += lost_sd;
    }

    #[inline(always)]
    fn merge_from(&mut self, other: &Self) {
        self.merge(other);
    }

    fn into_stat_result(self, def: &PlainStatDef) -> StatResult {
        self.into_result(def)
    }
}

impl StatAccSink for CoreStatAcc {
    const NEEDS_EXTENDED: bool = false;
    const NEEDS_EV: bool = true;

    #[inline(always)]
    fn add_opps(&mut self, n: u64) {
        self.opps += n;
    }

    #[inline(always)]
    fn add_value(&mut self, v: f64) {
        self.value_sum += v;
    }

    #[inline(always)]
    fn record_action(
        &mut self,
        net_bb: f64,
        ev_net_bb: f64,
        ev_node_bb: f64,
        net_node_bb: f64,
        _st_ev: &[f64; 4],
        _net_cur: f64,
        _ev_cur: f64,
        _won_any: u64,
        _went_sd: u64,
        _won_sd: u64,
        _lost_sd: u64,
    ) {
        self.actions += 1;
        self.net_bb_total += net_bb;
        self.ev_net_bb_total += ev_net_bb;
        self.ev_from_node_bb_total += ev_node_bb;
        self.net_from_node_bb_total += net_node_bb;
    }

    #[inline(always)]
    fn merge_from(&mut self, other: &Self) {
        self.actions += other.actions;
        self.opps += other.opps;
        self.value_sum += other.value_sum;
        self.net_bb_total += other.net_bb_total;
        self.ev_net_bb_total += other.ev_net_bb_total;
        self.ev_from_node_bb_total += other.ev_from_node_bb_total;
        self.net_from_node_bb_total += other.net_from_node_bb_total;
    }

    fn into_stat_result(self, def: &PlainStatDef) -> StatResult {
        StatAccumulator {
            actions: self.actions,
            opps: self.opps,
            value_sum: self.value_sum,
            net_bb_total: self.net_bb_total,
            ev_net_bb_total: self.ev_net_bb_total,
            ev_from_node_bb_total: self.ev_from_node_bb_total,
            net_from_node_bb_total: self.net_from_node_bb_total,
            ..StatAccumulator::default()
        }
        .into_result(def)
    }
}

impl StatAccSink for CountsOnlyAcc {
    const NEEDS_EXTENDED: bool = false;
    const NEEDS_EV: bool = false;

    #[inline(always)]
    fn add_opps(&mut self, n: u64) {
        self.opps += n;
    }

    #[inline(always)]
    fn add_value(&mut self, _v: f64) {}

    #[inline(always)]
    fn record_action(
        &mut self,
        _net_bb: f64,
        _ev_net_bb: f64,
        _ev_node_bb: f64,
        _net_node_bb: f64,
        _st_ev: &[f64; 4],
        _net_cur: f64,
        _ev_cur: f64,
        _won_any: u64,
        _went_sd: u64,
        _won_sd: u64,
        _lost_sd: u64,
    ) {
        self.actions += 1;
    }

    #[inline(always)]
    fn merge_from(&mut self, other: &Self) {
        self.actions += other.actions;
        self.opps += other.opps;
    }

    fn into_stat_result(self, def: &PlainStatDef) -> StatResult {
        StatAccumulator {
            actions: self.actions,
            opps: self.opps,
            ..StatAccumulator::default()
        }
        .into_result(def)
    }
}

impl StatAccSink for CompactFreqAcc {
    const NEEDS_EXTENDED: bool = false;
    const NEEDS_EV: bool = true;

    #[inline(always)]
    fn add_opps(&mut self, n: u64) {
        self.opps += n;
    }

    #[inline(always)]
    fn add_value(&mut self, _v: f64) {}

    #[inline(always)]
    fn record_action(
        &mut self,
        net_bb: f64,
        _ev_net_bb: f64,
        ev_node_bb: f64,
        _net_node_bb: f64,
        _st_ev: &[f64; 4],
        _net_cur: f64,
        _ev_cur: f64,
        _won_any: u64,
        _went_sd: u64,
        _won_sd: u64,
        _lost_sd: u64,
    ) {
        self.actions += 1;
        self.net_bb_total += net_bb;
        self.ev_from_node_bb_total += ev_node_bb;
    }

    #[inline(always)]
    fn merge_from(&mut self, other: &Self) {
        self.merge(other);
    }

    fn into_stat_result(self, def: &PlainStatDef) -> StatResult {
        StatAccumulator {
            actions: self.actions,
            opps: self.opps,
            net_bb_total: self.net_bb_total,
            ev_from_node_bb_total: self.ev_from_node_bb_total,
            ..StatAccumulator::default()
        }
        .into_result(def)
    }
}

/// Honest stat result: stores exact raw integers + raw totals; `pct`/`value` are `None` (`--` / `NO_DATA`)
/// whenever `opps == 0` or an expression evaluates to undefined/div-by-zero (NEVER substitutes `0`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatResult {
    pub id: String,
    pub actions: u64,
    pub opps: u64,
    /// Frequency percentage (`0.0..=100.0`) for Frequency stats; `None` when `opps == 0` or non-frequency.
    pub pct: Option<f64>,
    /// Primary unrounded value (frequency %, mean * scale, count, or expression value); `None` = `NO_DATA`.
    pub value: Option<f64>,
    pub ev_net_bb_total: f64,
    pub ev_from_node_bb_total: f64,
    pub ev_from_street_bb_total: [f64; 4],
    pub net_bb_total: f64,
    pub net_from_node_bb_total: f64,
    pub net_currency_total: f64,
    pub ev_currency_total: f64,
    pub won_any_pot_cases: u64,
    pub went_to_sd_cases: u64,
    pub won_at_sd_cases: u64,
    pub lost_at_sd_cases: u64,
}

impl StatResult {
    #[inline]
    pub fn is_no_data(&self) -> bool {
        self.value.is_none()
    }

    pub fn display_value(&self, decimals: usize) -> String {
        match self.value {
            Some(v) => format!("{v:.decimals$}"),
            None => "--".to_string(),
        }
    }

    pub fn from_expression(id: String, value: Option<f64>) -> Self {
        Self {
            id,
            actions: 0,
            opps: 0,
            pct: None,
            value,
            ev_net_bb_total: 0.0,
            ev_from_node_bb_total: 0.0,
            ev_from_street_bb_total: [0.0; 4],
            net_bb_total: 0.0,
            net_from_node_bb_total: 0.0,
            net_currency_total: 0.0,
            ev_currency_total: 0.0,
            won_any_pot_cases: 0,
            went_to_sd_cases: 0,
            won_at_sd_cases: 0,
            lost_at_sd_cases: 0,
        }
    }
}

// ============================================================================
// Zero-Allocation Per-Hand Replay Scratch & Decision Context
// ============================================================================

#[derive(Copy, Clone, Debug)]
pub(crate) struct DecisionCtx {
    pub event_idx: u16,
    pub street: Street,
    pub action: ActionKind,
    pub ev_flags: u32,
    pub nth: u8,
    pub n_bets: u8,
    pub n_callers: u8,
    pub n_checked: u8,
    pub n_short: u8,
    pub n_limpers: u8,
    pub n_street: u8,
    pub n_street_active: u8,
    pub n_active_with_chips: u8,
    pub n_left: u8,
    pub hero_pf_raise_level: u8,
    pub aggr_pos: u8,
    pub hu_opp_pos: u8,
    pub aggr_allin: bool,
    pub aggr_is_pfa: bool,
    pub pfa_in: bool,
    pub pfa_before: bool,
    pub pfa_allin: bool,
    pub unopened: bool,
    pub had_raise_on_street: bool,
    pub is_last_for_hero_on_street: bool,
    pub is_last_nonfold_on_street: bool,
    pub is_ip_all: bool,
    pub is_oop_all: bool,
    pub is_ip_vpiped: bool,
    pub is_oop_vpiped: bool,
    pub strict_allin: bool,
    pub h2n_allin: bool,
    pub eff_allin: bool,
    pub full_raise: bool,
    pub incomplete_allin: bool,
    pub raise_avail: bool,
    pub nai_raise_avail: bool,
    pub full_raise_avail: bool,
    pub call_is_allin: bool,
    pub call_is_h2n_allin: bool,
    pub facing_allin: bool,
    pub facing_h2n_allin: bool,
    pub facing_short_allin: bool,
    pub hero_prev_flags: u8,
    pub street_nonfold_tok_end: u8,
    pub street_tok_end: usize,
    pub all_tok_end: usize,
    pub time_ms: u32,
    pub own_stack_before: Units,
    pub eff_stack_at_decision: Units,
    pub eff_stack_vpiped: Units,
    pub pairwise_eff_stack: Units,
    pub own_total_street: Units,
    pub eff_total_street: Units,
    pub eff_total_street_vpiped: Units,
    pub remaining_after: Units,
    pub pot_before: Units,
    pub street_initial_pot: Units,
    pub to_call: Units,
    pub amount: Units,
    pub effective_amount: Units,
    pub total_street_bet: Units,
    pub effective_total_street_bet: Units,
    pub facing_bet_before: Units,
    pub prev_bet_increment: Units,
    pub aggr_bet_eff: Units,
    pub aggr_pot_before: Units,
    pub facing_aggr_bet_eff: Units,
    pub facing_aggr_pot_before: Units,
    pub facing_aggr_prev_bet: Units,
    pub facing_aggr_total_bet: Units,
    pub facing_aggr_to_call: Units,
    pub facing_aggr_eff_new_bet: Units,
    pub facing_aggr_is_raise: bool,
    pub actor_net_invested_before: Units,
    pub ev_from_node_units: Units,
    pub net_from_node_units: Units,
    /// Precomputed 0-ULP `SizeToPotBp` fallback when `pot_before == 0` (Lean `decisions_lines.bin` hydration).
    /// Always `f64::NAN` during full replay.
    pub size_to_pot_bp_cached: f64,
}

const PREV_HAS_CHECK: u8 = 1 << 0;
const PREV_HAS_CALL: u8 = 1 << 1;
const PREV_HAS_BET: u8 = 1 << 2;
const PREV_HAS_RAISE: u8 = 1 << 3;
const PREV_ONLY_CHECK: u8 = 1 << 4;

impl DecisionCtx {
    #[inline]
    pub fn is_mode_allin(&self, mode: AllInMode) -> bool {
        match mode {
            AllInMode::Strict => self.eff_allin || self.strict_allin,
            AllInMode::H2n15Bb => self.h2n_allin || self.eff_allin || self.strict_allin,
        }
    }

    #[inline]
    pub fn matches_hero_prev(&self, m: HeroPrevMatch) -> bool {
        match m {
            HeroPrevMatch::Empty => self.nth == 0,
            HeroPrevMatch::Check => (self.hero_prev_flags & PREV_ONLY_CHECK) != 0,
            HeroPrevMatch::HasCheck => (self.hero_prev_flags & PREV_HAS_CHECK) != 0,
            HeroPrevMatch::EmptyOrCheck => {
                self.nth == 0 || (self.hero_prev_flags & PREV_ONLY_CHECK) != 0
            }
            HeroPrevMatch::HasBetOrRaise => {
                (self.hero_prev_flags & (PREV_HAS_BET | PREV_HAS_RAISE)) != 0
            }
            HeroPrevMatch::HasCall => (self.hero_prev_flags & PREV_HAS_CALL) != 0,
            HeroPrevMatch::NonEmpty => self.nth > 0,
        }
    }

    #[inline]
    pub fn size_to_pot_bp(&self) -> Option<i64> {
        let num = if self.effective_amount > 0 {
            self.effective_amount
        } else {
            self.amount
        };
        ratio_bp(num, self.pot_before)
    }

    #[inline]
    pub fn size_to_initial_pot_bp(&self) -> Option<i64> {
        let num = if self.effective_amount > 0 {
            self.effective_amount
        } else {
            self.amount
        };
        let denom = if self.street_initial_pot > 0 {
            self.street_initial_pot
        } else if self.street == Street::Preflop {
            self.pot_before
        } else {
            0
        };
        ratio_bp(num, denom)
    }

    #[inline]
    pub fn size_to_prev_action_bp(&self, bb_units: Units) -> Option<i64> {
        if self.facing_bet_before > 0 {
            let denom = if self.street == Street::Preflop && self.n_bets == 0 {
                self.facing_bet_before.max(bb_units)
            } else {
                self.facing_bet_before
            };
            ratio_bp(self.total_street_bet, denom)
        } else if self.street == Street::Preflop {
            ratio_bp(self.total_street_bet, bb_units)
        } else {
            // Postflop first bet has no prior action on this street.
            None
        }
    }

    #[inline]
    pub fn size_pl_pot_pct_bp(&self) -> Option<i64> {
        let eff = if self.effective_amount > 0 {
            self.effective_amount
        } else {
            self.amount
        };
        if matches!(self.action, ActionKind::Raise) && self.facing_bet_before > 0 {
            let hero_street_before = (self.total_street_bet - self.amount).max(0);
            let eff_new_bet = hero_street_before + eff;
            let raise_inc = (eff_new_bet - self.facing_bet_before).max(0);
            let pot_after_call = self.pot_before + self.to_call;
            ratio_bp(raise_inc, pot_after_call)
        } else {
            ratio_bp(eff, self.pot_before)
        }
    }

    #[inline]
    pub fn size_in_bb_bp(&self, bb_units: Units) -> Option<i64> {
        let amt = if self.total_street_bet > 0 {
            self.total_street_bet
        } else if self.effective_amount > 0 {
            self.effective_amount
        } else {
            self.amount
        };
        ratio_bp(amt, bb_units)
    }

    #[inline]
    pub fn facing_size_to_pot_bp(&self) -> Option<i64> {
        if self.facing_aggr_bet_eff > 0 && self.facing_aggr_pot_before > 0 {
            ratio_bp(self.facing_aggr_bet_eff, self.facing_aggr_pot_before)
        } else {
            None
        }
    }

    #[inline]
    pub fn facing_size_to_initial_pot_bp(&self) -> Option<i64> {
        let denom = if self.street_initial_pot > 0 {
            self.street_initial_pot
        } else if self.street == Street::Preflop {
            self.facing_aggr_pot_before
        } else {
            0
        };
        if self.facing_aggr_bet_eff > 0 && denom > 0 {
            ratio_bp(self.facing_aggr_bet_eff, denom)
        } else {
            None
        }
    }

    #[inline]
    pub fn facing_size_to_prev_action_bp(&self, bb_units: Units) -> Option<i64> {
        let num = if self.facing_aggr_total_bet > 0 {
            self.facing_aggr_total_bet
        } else {
            self.facing_bet_before
        };
        if num <= 0 {
            return None;
        }
        if self.facing_aggr_prev_bet > 0 {
            let denom = if self.street == Street::Preflop && self.facing_aggr_prev_bet < bb_units {
                bb_units
            } else {
                self.facing_aggr_prev_bet
            };
            ratio_bp(num, denom)
        } else if self.street == Street::Preflop {
            ratio_bp(num, bb_units)
        } else {
            // Postflop first bet has no prior action on this street.
            None
        }
    }

    #[inline]
    pub fn facing_size_pl_pot_pct_bp(&self) -> Option<i64> {
        if self.facing_aggr_bet_eff <= 0 || self.facing_aggr_pot_before <= 0 {
            return None;
        }
        if self.facing_aggr_is_raise && self.facing_aggr_prev_bet > 0 {
            let eff_new = if self.facing_aggr_eff_new_bet > 0 {
                self.facing_aggr_eff_new_bet
            } else if self.facing_aggr_total_bet > 0 {
                self.facing_aggr_total_bet
            } else {
                self.facing_bet_before
            };
            let raise_inc = (eff_new - self.facing_aggr_prev_bet).max(0);
            let pot_after_call = self.facing_aggr_pot_before + self.facing_aggr_to_call;
            ratio_bp(raise_inc, pot_after_call)
        } else {
            ratio_bp(self.facing_aggr_bet_eff, self.facing_aggr_pot_before)
        }
    }

    #[inline]
    pub fn facing_size_in_bb_bp(&self, bb_units: Units) -> Option<i64> {
        let num = if self.facing_aggr_total_bet > 0 {
            self.facing_aggr_total_bet
        } else {
            self.facing_bet_before
        };
        if num > 0 {
            ratio_bp(num, bb_units)
        } else {
            None
        }
    }
}

/// Lazy per-hand cache for H2N3 flop/turn/river board texture bitmasks (`Cell`-based so `&EvalView`
/// stays immutable and multi-seat scans reuse the same computed board bits across all seats!).
pub(crate) struct HandBoardMaskCache {
    hand_uid: std::cell::Cell<u64>,
    /// Bit 0 = flop computed, bit 1 = flop valid, bit 2 = turn computed, bit 3 = turn valid,
    /// bit 4 = river computed, bit 5 = river valid.
    state: std::cell::Cell<u8>,
    flop_bits: std::cell::Cell<u64>,
    turn_bits: std::cell::Cell<u64>,
    river_bits: std::cell::Cell<u64>,
}

impl HandBoardMaskCache {
    #[inline]
    pub fn new() -> Self {
        Self {
            hand_uid: std::cell::Cell::new(u64::MAX),
            state: std::cell::Cell::new(0),
            flop_bits: std::cell::Cell::new(0),
            turn_bits: std::cell::Cell::new(0),
            river_bits: std::cell::Cell::new(0),
        }
    }

    #[inline]
    fn ensure_hand(&self, hand_uid: u64) -> u8 {
        if self.hand_uid.get() != hand_uid {
            self.hand_uid.set(hand_uid);
            self.state.set(0);
            0
        } else {
            self.state.get()
        }
    }

    #[inline]
    pub fn eval_flop(&self, hand: &HandRec, mask: u64) -> bool {
        if mask == 0 {
            return false;
        }
        let st = self.ensure_hand(hand.hand_uid);
        let bits = if (st & 1) != 0 {
            if (st & 2) != 0 {
                Some(self.flop_bits.get())
            } else {
                None
            }
        } else {
            let computed = compute_h2n_flop_board_bits(hand);
            let mut next = st | 1;
            if let Some(b) = computed {
                self.flop_bits.set(b);
                next |= 2;
            }
            self.state.set(next);
            computed
        };
        match_h2n_flop_board_bits(bits, mask)
    }

    #[inline]
    pub fn eval_turn(&self, hand: &HandRec, mask: u64) -> bool {
        if mask == 0 {
            return false;
        }
        let st = self.ensure_hand(hand.hand_uid);
        let bits = if (st & 4) != 0 {
            if (st & 8) != 0 {
                Some(self.turn_bits.get())
            } else {
                None
            }
        } else {
            let computed = compute_h2n_turn_board_bits(hand);
            let mut next = st | 4;
            if let Some(b) = computed {
                self.turn_bits.set(b);
                next |= 8;
            }
            self.state.set(next);
            computed
        };
        match_h2n_turn_board_bits(bits, mask)
    }

    #[inline]
    pub fn eval_river(&self, hand: &HandRec, mask: u64) -> bool {
        if mask == 0 {
            return false;
        }
        let st = self.ensure_hand(hand.hand_uid);
        let bits = if (st & 16) != 0 {
            if (st & 32) != 0 {
                Some(self.river_bits.get())
            } else {
                None
            }
        } else {
            let computed = compute_h2n_river_board_bits(hand);
            let mut next = st | 16;
            if let Some(b) = computed {
                self.river_bits.set(b);
                next |= 32;
            }
            self.state.set(next);
            computed
        };
        match_h2n_river_board_bits(bits, mask)
    }
}

/// Reusable per-thread hand replay scratchpad (ZERO heap allocations per hand after warmup).
pub(crate) struct HandScratch {
    pub street_tokens: [Vec<LineToken>; 4],
    pub all_tokens: Vec<LineToken>,
    pub decisions: Vec<DecisionCtx>,
    pub hero_street_actions: [[u8; 8]; 4],
    pub hero_street_len: [u8; 4],
    pub seat_positions: [u8; 16],
    pub first_bettor: [u8; 4],
    pub nb_street: [u8; 4],
    /// Total Bet + Raise events on each street (including incomplete all-ins), matching `LineAction::Bet/Raise/BetOrRaise` 1:1.
    pub aggr_count_street: [u8; 4],
    pub n_street_start: [u8; 4],
    pub n_active_start: [u8; 4],
    pub street_initial_pot: [Units; 4],
    pub hero_net_invested_at_street: [Units; 4],
    pub pfa_seat: u8,
    pub opener_seat: u8,
    pub open_to_units: Units,
    pub open_first_in: Option<bool>,
    pub pf_raises: u8,
    pub n_limpers_total: u8,
    pub is_walk: bool,
    pub acted_pre: bool,
    pub acted_flop: bool,
    pub vpip: bool,
    pub pfr: bool,
    pub saw_flop: bool,
    pub saw_turn: bool,
    pub saw_river: bool,
    pub went_to_sd: bool,
    pub hero_had_allin: bool,
    pub hero_posted_straddle: bool,
    pub starting_eff_stack: Units,
    pub first_dec_own_stack: Units,
    pub first_dec_eff_stack: Units,
    pub first_dec_eff_vpip: Units,
    pub first_dec_pairwise: Units,
    pub board_mask_cache: HandBoardMaskCache,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct ReplayOpts {
    /// Bits 0..3: populate `street_tokens[st]`; bit 4: populate `all_tokens`; bit 5: compute `LineToken::size_to_pot_bp`.
    pub line_mask: u8,
    /// Whether any stat in the batch inspects non-hero seat positions (`OpenerPosIn`/`AggrPosIn`/`OppPosIn`/`LineStep::position`).
    pub need_seat_positions: bool,
    /// Whether any hand-scope stat needs events occurring AFTER hero has already folded.
    pub need_after_hero_fold: bool,
    /// Highest street (`0`=Preflop, `1`=Flop, `2`=Turn, `3`=River) that any stat in the batch can inspect.
    /// Replay stops immediately once an event on a later street is encountered.
    pub max_street: u8,
}

impl ReplayOpts {
    #[allow(dead_code)]
    pub const FULL: Self = Self {
        line_mask: 0x7F,
        need_seat_positions: true,
        need_after_hero_fold: true,
        max_street: 3,
    };
}

impl HandScratch {
    pub fn new() -> Self {
        Self {
            street_tokens: [
                Vec::with_capacity(16),
                Vec::with_capacity(12),
                Vec::with_capacity(12),
                Vec::with_capacity(12),
            ],
            all_tokens: Vec::with_capacity(32),
            decisions: Vec::with_capacity(12),
            hero_street_actions: [[0; 8]; 4],
            hero_street_len: [0; 4],
            seat_positions: [0; 16],
            first_bettor: [0xFF; 4],
            nb_street: [0; 4],
            aggr_count_street: [0; 4],
            n_street_start: [0; 4],
            n_active_start: [0; 4],
            street_initial_pot: [0; 4],
            hero_net_invested_at_street: [0; 4],
            pfa_seat: 0xFF,
            opener_seat: 0xFF,
            open_to_units: 0,
            open_first_in: None,
            pf_raises: 0,
            n_limpers_total: 0,
            is_walk: false,
            acted_pre: false,
            acted_flop: false,
            vpip: false,
            pfr: false,
            saw_flop: false,
            saw_turn: false,
            saw_river: false,
            went_to_sd: false,
            hero_had_allin: false,
            hero_posted_straddle: false,
            starting_eff_stack: 0,
            first_dec_own_stack: 0,
            first_dec_eff_stack: 0,
            first_dec_eff_vpip: 0,
            first_dec_pairwise: 0,
            board_mask_cache: HandBoardMaskCache::new(),
        }
    }

    #[inline]
    pub(crate) fn eval_h2n_flop_board_mask_cached(&self, hand: &HandRec, mask: u64) -> bool {
        self.board_mask_cache.eval_flop(hand, mask)
    }

    #[inline]
    pub(crate) fn eval_h2n_turn_board_mask_cached(&self, hand: &HandRec, mask: u64) -> bool {
        self.board_mask_cache.eval_turn(hand, mask)
    }

    #[inline]
    pub(crate) fn eval_h2n_river_board_mask_cached(&self, hand: &HandRec, mask: u64) -> bool {
        self.board_mask_cache.eval_river(hand, mask)
    }

    #[inline]
    pub fn reset_for_no_replay(&mut self, player: &PlayerHandRec) {
        for s in &mut self.street_tokens {
            s.clear();
        }
        self.all_tokens.clear();
        self.decisions.clear();
        self.hero_street_len = [0; 4];
        self.seat_positions = [0; 16];
        self.first_bettor = [0xFF; 4];
        self.nb_street = [0; 4];
        self.aggr_count_street = [0; 4];
        self.n_street_start = [0; 4];
        self.n_active_start = [0; 4];
        self.street_initial_pot = [0; 4];
        self.hero_net_invested_at_street = [0; 4];
        self.pfa_seat = 0xFF;
        self.opener_seat = 0xFF;
        self.open_to_units = 0;
        self.open_first_in = None;
        self.pf_raises = 0;
        self.n_limpers_total = 0;
        self.acted_pre = false;
        self.acted_flop = false;
        self.vpip = false;
        self.pfr = false;
        self.saw_flop = (player.preflop_flags & pf_flags::SAW_FLOP) != 0;
        self.saw_turn = (player.preflop_flags & pf_flags::SAW_TURN) != 0;
        self.saw_river = (player.preflop_flags & pf_flags::SAW_RIVER) != 0;
        self.went_to_sd = (player.preflop_flags & pf_flags::WENT_TO_SD) != 0;
        self.is_walk = (player.preflop_flags & pf_flags::BB_WALK) != 0;
        self.hero_had_allin = (player.preflop_flags & pf_flags::HAD_ALLIN) != 0;
        self.hero_posted_straddle = (player.preflop_flags & pf_flags::POSTED_STRADDLE) != 0;
        self.starting_eff_stack = 0;
        self.first_dec_own_stack = 0;
        self.first_dec_eff_stack = 0;
        self.first_dec_eff_vpip = 0;
        self.first_dec_pairwise = 0;
    }

    #[inline]
    pub fn pot_type(&self) -> PotType {
        match self.pf_raises {
            0 => PotType::Limp,
            1 => {
                if self.open_first_in == Some(true) {
                    PotType::Srp
                } else {
                    PotType::Iso
                }
            }
            2 => PotType::ThreeBetPot,
            _ => PotType::FourBetPlusPot,
        }
    }

    #[inline]
    pub fn opener_pos(&self) -> u8 {
        if self.opener_seat < 16 {
            self.seat_positions[self.opener_seat as usize]
        } else {
            0
        }
    }

    #[inline]
    pub fn hero_line_matches(&self, st: Street, m: StreetLineMatch) -> bool {
        let s = (st as usize).min(3);
        let len = self.hero_street_len[s] as usize;
        let acts = &self.hero_street_actions[s][..len];
        match m {
            StreetLineMatch::Empty => len == 0,
            StreetLineMatch::SingleBet => len == 1 && acts[0] == ActionKind::Bet as u8,
            StreetLineMatch::SingleCheck => len == 1 && acts[0] == ActionKind::Check as u8,
            StreetLineMatch::SingleCall => len == 1 && acts[0] == ActionKind::Call as u8,
            StreetLineMatch::CallOrCheckCall => {
                (len == 1 && acts[0] == ActionKind::Call as u8)
                    || (len == 2
                        && acts[0] == ActionKind::Check as u8
                        && acts[1] == ActionKind::Call as u8)
            }
            StreetLineMatch::StartsWithCheck => len >= 1 && acts[0] == ActionKind::Check as u8,
            StreetLineMatch::ContainsBet => acts.contains(&(ActionKind::Bet as u8)),
            StreetLineMatch::ContainsRaise => acts.contains(&(ActionKind::Raise as u8)),
            StreetLineMatch::ContainsCall => acts.contains(&(ActionKind::Call as u8)),
            StreetLineMatch::ContainsBetOrRaise => acts
                .iter()
                .any(|&a| a == ActionKind::Bet as u8 || a == ActionKind::Raise as u8),
            StreetLineMatch::NoBetOrRaise => !acts
                .iter()
                .any(|&a| a == ActionKind::Bet as u8 || a == ActionKind::Raise as u8),
        }
    }

    #[inline]
    pub fn first_bettor_matches(&self, st: Street, role: StreetRole, hero_seat: u8) -> bool {
        let fb = self.first_bettor[(st as usize).min(3)];
        match role {
            StreetRole::None => fb == 0xFF,
            StreetRole::Me => fb != 0xFF && fb == hero_seat,
            StreetRole::Pfa => fb != 0xFF && fb == self.pfa_seat,
            StreetRole::Other => fb != 0xFF && fb != hero_seat && fb != self.pfa_seat,
            StreetRole::AnyBettor => fb != 0xFF,
        }
    }

    /// Replay a hand's `EventV2Rec` stream in a single linear pass with ZERO heap allocations.
    #[allow(dead_code)]
    pub fn replay(&mut self, hand: &HandRec, player: &PlayerHandRec, events: &[EventV2Rec]) {
        self.replay_with_opts(hand, player, events, ReplayOpts::FULL);
    }
}

/// Replays a single hand's event stream once, forwarding per-hero updates to `SingleSeatSink` or `MultiSeatSink`.
trait ReplaySink {
    fn seed_stacks(
        &self,
        seat_stack: &mut [i64; 16],
        seat_stack_known: &mut [bool; 16],
        seat_initial_stack: &mut [i64; 16],
        seat_initial_known: &mut [bool; 16],
    );
    fn on_street_enter(&mut self, scratch: &mut HandScratch, st_i: usize, folded: &[bool; 16]);
    fn on_post(
        &mut self,
        scratch: &mut HandScratch,
        seat: u8,
        invested_after: Units,
        is_straddle: bool,
    );
    fn on_uncalled_return(&mut self, seat: u8, amount: Units);
    fn on_synthesized_fold(&mut self, seat: u8, st_u8: u8);
    fn wants_decision(&self, seat: u8, st_u8: u8) -> bool;
    fn hero_net_inv_and_ev(&self, seat: u8, actor_invested_before: Units) -> (Units, Units, Units);
    #[allow(clippy::too_many_arguments)]
    fn push_decision(
        &mut self,
        scratch: &mut HandScratch,
        seat: u8,
        st_u8: u8,
        act: ActionKind,
        is_strict_ai: bool,
        own_stack_before: Units,
        eff_stack_at_decision: Units,
        eff_stack_vpiped: Units,
        pairwise_eff_stack: Units,
        dec: DecisionCtx,
        invested_after: Units,
    );
    fn finalize_street(&mut self, scratch: &mut HandScratch, seat_nth: &[u8; 16], last_nf: u16);
    #[allow(clippy::too_many_arguments)]
    fn on_fold_action(
        &mut self,
        scratch: &HandScratch,
        seat: u8,
        st_u8: u8,
        need_after_hero_fold: bool,
        seat_nth: &[u8; 16],
        last_nf: u16,
        seat_initial_known: &[bool; 16],
        seat_initial_stack: &[i64; 16],
        n_players: usize,
    ) -> bool;
    fn on_vpip_call(&mut self, scratch: &mut HandScratch, seat: u8);
    fn on_vpip_pfr_aggr(&mut self, scratch: &mut HandScratch, seat: u8);
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &mut self,
        scratch: &mut HandScratch,
        hand: &HandRec,
        opts: ReplayOpts,
        stopped_early: bool,
        street_started: &[bool; 4],
        seat_initial_known: &[bool; 16],
        seat_initial_stack: &[i64; 16],
        n_players: usize,
    );
}

#[inline]
fn finalize_street_decisions(
    decisions: &mut [DecisionCtx],
    start: usize,
    hero_nth: u8,
    last_nf: u16,
) {
    for d in &mut decisions[start..] {
        d.is_last_for_hero_on_street = hero_nth > 0 && d.nth + 1 == hero_nth;
        d.is_last_nonfold_on_street = d.action != ActionKind::Fold && d.event_idx == last_nf;
    }
}

#[inline]
fn compute_max_other_initial(
    seat: usize,
    n_players: usize,
    seat_initial_known: &[bool; 16],
    seat_initial_stack: &[i64; 16],
) -> (bool, Units) {
    let mut max_other: Units = 0;
    let mut any_other = false;
    for j in 0..n_players.min(16) {
        if j != seat && seat_initial_known[j] {
            if !any_other || seat_initial_stack[j] > max_other {
                max_other = seat_initial_stack[j];
                any_other = true;
            }
        }
    }
    (any_other, max_other)
}

#[inline]
fn init_pf_rank_from_positions(
    seat_positions: &[u8; 16],
    n_players: usize,
    bb_seat: u8,
    hero_seat: u8,
    hero_canon_pos: u8,
    pf_rank: &mut [u8; 16],
) -> bool {
    if n_players < 2 {
        return false;
    }
    let first_pf = if n_players == 2 {
        if (bb_seat as usize) < n_players {
            Some(bb_seat as usize)
        } else if (hero_seat as usize) < n_players {
            Some(if hero_canon_pos == Position::Bb as u8 {
                hero_seat as usize
            } else {
                1 - (hero_seat as usize)
            })
        } else {
            None
        }
    } else {
        (0..n_players)
            .find(|&j| seat_positions[j] == Position::Sb as u8)
            .or_else(|| (0..n_players).find(|&j| seat_positions[j] == Position::Bb as u8))
            .or_else(|| {
                (0..n_players)
                    .find(|&j| seat_positions[j] == Position::Btn as u8)
                    .map(|btn| (btn + 1) % n_players)
            })
    };
    if let Some(fp) = first_pf {
        for j in 0..n_players {
            pf_rank[j] = ((j + n_players - fp) % n_players) as u8;
        }
        true
    } else {
        false
    }
}

struct SingleSeatSink<'a> {
    player: &'a PlayerHandRec,
    hero_seat: u8,
    invested_so_far: Units,
    returned_so_far: Units,
    first_dec_recorded: bool,
    hero_folded_on_street: u8,
    dec_street_start: usize,
}

impl ReplaySink for SingleSeatSink<'_> {
    #[inline]
    fn seed_stacks(
        &self,
        seat_stack: &mut [i64; 16],
        seat_stack_known: &mut [bool; 16],
        seat_initial_stack: &mut [i64; 16],
        seat_initial_known: &mut [bool; 16],
    ) {
        let s = self.hero_seat as usize;
        if s < 16 {
            seat_stack[s] = self.player.starting_stack;
            seat_stack_known[s] = true;
            seat_initial_stack[s] = self.player.starting_stack;
            seat_initial_known[s] = true;
        }
    }

    #[inline]
    fn on_street_enter(&mut self, scratch: &mut HandScratch, st_i: usize, folded: &[bool; 16]) {
        scratch.hero_net_invested_at_street[st_i] = self.invested_so_far - self.returned_so_far;
        if (self.hero_seat as usize) < 16 && !folded[self.hero_seat as usize] {
            match st_i {
                1 => scratch.saw_flop = true,
                2 => scratch.saw_turn = true,
                3 => scratch.saw_river = true,
                _ => {}
            }
        }
    }

    #[inline]
    fn on_post(
        &mut self,
        scratch: &mut HandScratch,
        seat: u8,
        invested_after: Units,
        is_straddle: bool,
    ) {
        if seat == self.hero_seat {
            if is_straddle {
                scratch.hero_posted_straddle = true;
            }
            self.invested_so_far = invested_after;
        }
    }

    #[inline]
    fn on_uncalled_return(&mut self, seat: u8, amount: Units) {
        if seat == self.hero_seat {
            self.returned_so_far += amount;
        }
    }

    #[inline]
    fn on_synthesized_fold(&mut self, seat: u8, st_u8: u8) {
        if seat == self.hero_seat && self.hero_folded_on_street == 0xFF {
            self.hero_folded_on_street = st_u8;
        }
    }

    #[inline]
    fn wants_decision(&self, seat: u8, st_u8: u8) -> bool {
        seat == self.hero_seat
            && (st_u8 == 0 || (self.player.preflop_flags & pf_flags::SAW_FLOP) != 0)
    }

    #[inline]
    fn hero_net_inv_and_ev(&self, _seat: u8, actor_invested_before: Units) -> (Units, Units, Units) {
        (
            actor_invested_before - self.returned_so_far,
            self.player.ev_net_units,
            self.player.net_units,
        )
    }

    #[inline]
    fn push_decision(
        &mut self,
        scratch: &mut HandScratch,
        _seat: u8,
        st_u8: u8,
        act: ActionKind,
        is_strict_ai: bool,
        own_stack_before: Units,
        eff_stack_at_decision: Units,
        eff_stack_vpiped: Units,
        pairwise_eff_stack: Units,
        dec: DecisionCtx,
        invested_after: Units,
    ) {
        if st_u8 == 0 {
            scratch.acted_pre = true;
        } else if st_u8 == 1 {
            scratch.acted_flop = true;
        }
        if is_strict_ai {
            scratch.hero_had_allin = true;
        }
        if !self.first_dec_recorded {
            self.first_dec_recorded = true;
            scratch.first_dec_own_stack = own_stack_before;
            scratch.first_dec_eff_stack = eff_stack_at_decision;
            scratch.first_dec_eff_vpip = eff_stack_vpiped;
            scratch.first_dec_pairwise = pairwise_eff_stack;
        }
        scratch.decisions.push(dec);
        let st_i = st_u8 as usize;
        let hl = scratch.hero_street_len[st_i] as usize;
        if hl < 8 {
            scratch.hero_street_actions[st_i][hl] = act as u8;
            scratch.hero_street_len[st_i] = (hl + 1) as u8;
        }
        self.invested_so_far = invested_after;
    }

    #[inline]
    fn finalize_street(&mut self, scratch: &mut HandScratch, seat_nth: &[u8; 16], last_nf: u16) {
        if (self.hero_seat as usize) < 16 {
            finalize_street_decisions(
                &mut scratch.decisions,
                self.dec_street_start,
                seat_nth[self.hero_seat as usize],
                last_nf,
            );
        }
        self.dec_street_start = scratch.decisions.len();
    }

    #[inline]
    fn on_fold_action(
        &mut self,
        _scratch: &HandScratch,
        seat: u8,
        st_u8: u8,
        need_after_hero_fold: bool,
        _seat_nth: &[u8; 16],
        _last_nf: u16,
        _seat_initial_known: &[bool; 16],
        _seat_initial_stack: &[i64; 16],
        _n_players: usize,
    ) -> bool {
        if seat == self.hero_seat {
            self.hero_folded_on_street = st_u8;
            return !need_after_hero_fold;
        }
        false
    }

    #[inline]
    fn on_vpip_call(&mut self, scratch: &mut HandScratch, seat: u8) {
        if seat == self.hero_seat {
            scratch.vpip = true;
        }
    }

    #[inline]
    fn on_vpip_pfr_aggr(&mut self, scratch: &mut HandScratch, seat: u8) {
        if seat == self.hero_seat {
            scratch.vpip = true;
            scratch.pfr = true;
        }
    }

    #[inline]
    fn finish(
        &mut self,
        scratch: &mut HandScratch,
        hand: &HandRec,
        opts: ReplayOpts,
        stopped_early: bool,
        street_started: &[bool; 4],
        seat_initial_known: &[bool; 16],
        seat_initial_stack: &[i64; 16],
        n_players: usize,
    ) {
        if hand.board_lens[0] >= 3 && self.hero_folded_on_street != 0 {
            scratch.saw_flop = true;
        }
        if (!stopped_early || opts.max_street >= 1)
            && hand.board_lens[0] >= 4
            && self.hero_folded_on_street > 1
        {
            scratch.saw_turn = true;
        }
        if (!stopped_early || opts.max_street >= 2)
            && hand.board_lens[0] >= 5
            && self.hero_folded_on_street > 2
        {
            scratch.saw_river = true;
        }
        if !stopped_early {
            for st_i in 1..=3usize {
                if hand.board_lens[0] >= (st_i as u8) + 2 && !street_started[st_i] {
                    scratch.hero_net_invested_at_street[st_i] =
                        self.invested_so_far - self.returned_so_far;
                }
            }
        }
        if !self.first_dec_recorded {
            scratch.first_dec_own_stack = self.player.starting_stack;
            scratch.first_dec_eff_stack = self.player.starting_stack;
            scratch.first_dec_eff_vpip = self.player.starting_stack;
            scratch.first_dec_pairwise = self.player.starting_stack;
        }
        let (any_other_initial, max_other_initial) = compute_max_other_initial(
            self.hero_seat as usize,
            n_players,
            seat_initial_known,
            seat_initial_stack,
        );
        scratch.starting_eff_stack = if any_other_initial {
            self.player.starting_stack.min(max_other_initial)
        } else {
            self.player.starting_stack.min(scratch.first_dec_eff_stack)
        };
    }
}

struct SeatReplaySlot {
    decisions: Vec<DecisionCtx>,
    dec_street_start: usize,
    hero_street_actions: [[u8; 8]; 4],
    hero_street_len: [u8; 4],
    hero_net_invested_at_street: [Units; 4],
    acted_pre: bool,
    acted_flop: bool,
    vpip: bool,
    pfr: bool,
    saw_flop: bool,
    saw_turn: bool,
    saw_river: bool,
    went_to_sd: bool,
    is_walk: bool,
    hero_had_allin: bool,
    hero_posted_straddle: bool,
    starting_eff_stack: Units,
    first_dec_own_stack: Units,
    first_dec_eff_stack: Units,
    first_dec_eff_vpip: Units,
    first_dec_pairwise: Units,
    invested_so_far: Units,
    returned_so_far: Units,
    first_dec_recorded: bool,
    folded_on_street: u8,
    early_stopped_on_fold: bool,
    fold_max_other_initial: Units,
    fold_any_other_initial: bool,
    fold_opener_seat: u8,
    fold_pfa_seat: u8,
    ev_net_units: Units,
    net_units: Units,
    starting_stack: Units,
    preflop_flags: u64,
}

impl SeatReplaySlot {
    fn new() -> Self {
        Self {
            decisions: Vec::with_capacity(8),
            dec_street_start: 0,
            hero_street_actions: [[0; 8]; 4],
            hero_street_len: [0; 4],
            hero_net_invested_at_street: [0; 4],
            acted_pre: false,
            acted_flop: false,
            vpip: false,
            pfr: false,
            saw_flop: false,
            saw_turn: false,
            saw_river: false,
            went_to_sd: false,
            is_walk: false,
            hero_had_allin: false,
            hero_posted_straddle: false,
            starting_eff_stack: 0,
            first_dec_own_stack: 0,
            first_dec_eff_stack: 0,
            first_dec_eff_vpip: 0,
            first_dec_pairwise: 0,
            invested_so_far: 0,
            returned_so_far: 0,
            first_dec_recorded: false,
            folded_on_street: 0xFF,
            early_stopped_on_fold: false,
            fold_max_other_initial: 0,
            fold_any_other_initial: false,
            fold_opener_seat: 0xFF,
            fold_pfa_seat: 0xFF,
            ev_net_units: 0,
            net_units: 0,
            starting_stack: 0,
            preflop_flags: 0,
        }
    }

    #[inline]
    fn reset_for_player(&mut self, player: &PlayerHandRec) {
        self.decisions.clear();
        self.dec_street_start = 0;
        self.hero_street_len = [0; 4];
        self.hero_net_invested_at_street = [0; 4];
        self.acted_pre = false;
        self.acted_flop = false;
        self.vpip = false;
        self.pfr = false;
        self.saw_flop = (player.preflop_flags & pf_flags::SAW_FLOP) != 0;
        self.saw_turn = (player.preflop_flags & pf_flags::SAW_TURN) != 0;
        self.saw_river = (player.preflop_flags & pf_flags::SAW_RIVER) != 0;
        self.went_to_sd = (player.preflop_flags & pf_flags::WENT_TO_SD) != 0;
        self.is_walk = (player.preflop_flags & pf_flags::BB_WALK) != 0;
        self.hero_had_allin = (player.preflop_flags & pf_flags::HAD_ALLIN) != 0;
        self.hero_posted_straddle = (player.preflop_flags & pf_flags::POSTED_STRADDLE) != 0;
        self.starting_eff_stack = 0;
        self.first_dec_own_stack = 0;
        self.first_dec_eff_stack = 0;
        self.first_dec_eff_vpip = 0;
        self.first_dec_pairwise = 0;
        self.invested_so_far = 0;
        self.returned_so_far = 0;
        self.first_dec_recorded = false;
        self.folded_on_street = 0xFF;
        self.early_stopped_on_fold = false;
        self.fold_max_other_initial = 0;
        self.fold_any_other_initial = false;
        self.fold_opener_seat = 0xFF;
        self.fold_pfa_seat = 0xFF;
        self.ev_net_units = player.ev_net_units;
        self.net_units = player.net_units;
        self.starting_stack = player.starting_stack;
        self.preflop_flags = player.preflop_flags;
    }
}

struct MultiSeatSink<'a> {
    seats: &'a mut [SeatReplaySlot; 16],
    target_mask: u16,
    active_targets_mask: u16,
}

impl ReplaySink for MultiSeatSink<'_> {
    #[inline]
    fn seed_stacks(
        &self,
        _seat_stack: &mut [i64; 16],
        _seat_stack_known: &mut [bool; 16],
        _seat_initial_stack: &mut [i64; 16],
        _seat_initial_known: &mut [bool; 16],
    ) {
        // Must NOT pre-seed all targets' initial stacks before events: matches single-seat semantics
        // when an early folder finishes before another target has appeared in the event stream.
    }

    #[inline]
    fn on_street_enter(&mut self, _scratch: &mut HandScratch, st_i: usize, folded: &[bool; 16]) {
        let mut m = self.target_mask;
        while m != 0 {
            let s = m.trailing_zeros() as usize;
            m &= m - 1;
            let slot = &mut self.seats[s];
            if slot.early_stopped_on_fold {
                continue;
            }
            slot.hero_net_invested_at_street[st_i] = slot.invested_so_far - slot.returned_so_far;
            if !folded[s] {
                match st_i {
                    1 => slot.saw_flop = true,
                    2 => slot.saw_turn = true,
                    3 => slot.saw_river = true,
                    _ => {}
                }
            }
        }
    }

    #[inline]
    fn on_post(
        &mut self,
        _scratch: &mut HandScratch,
        seat: u8,
        invested_after: Units,
        is_straddle: bool,
    ) {
        if seat < 16 && (self.target_mask & (1u16 << seat)) != 0 {
            let slot = &mut self.seats[seat as usize];
            if !slot.early_stopped_on_fold {
                slot.invested_so_far = invested_after;
                if is_straddle {
                    slot.hero_posted_straddle = true;
                }
            }
        }
    }

    #[inline]
    fn on_uncalled_return(&mut self, seat: u8, amount: Units) {
        if seat < 16 && (self.target_mask & (1u16 << seat)) != 0 {
            let slot = &mut self.seats[seat as usize];
            if !slot.early_stopped_on_fold {
                slot.returned_so_far += amount;
            }
        }
    }

    #[inline]
    fn on_synthesized_fold(&mut self, seat: u8, st_u8: u8) {
        if seat < 16 && (self.target_mask & (1u16 << seat)) != 0 {
            let slot = &mut self.seats[seat as usize];
            if !slot.early_stopped_on_fold && slot.folded_on_street == 0xFF {
                slot.folded_on_street = st_u8;
            }
        }
    }

    #[inline]
    fn wants_decision(&self, seat: u8, st_u8: u8) -> bool {
        if seat >= 16 || (self.target_mask & (1u16 << seat)) == 0 {
            return false;
        }
        let slot = &self.seats[seat as usize];
        !slot.early_stopped_on_fold && (st_u8 == 0 || (slot.preflop_flags & pf_flags::SAW_FLOP) != 0)
    }

    #[inline]
    fn hero_net_inv_and_ev(&self, seat: u8, actor_invested_before: Units) -> (Units, Units, Units) {
        let slot = &self.seats[seat as usize];
        (
            actor_invested_before - slot.returned_so_far,
            slot.ev_net_units,
            slot.net_units,
        )
    }

    #[inline]
    fn push_decision(
        &mut self,
        _scratch: &mut HandScratch,
        seat: u8,
        st_u8: u8,
        act: ActionKind,
        is_strict_ai: bool,
        own_stack_before: Units,
        eff_stack_at_decision: Units,
        eff_stack_vpiped: Units,
        pairwise_eff_stack: Units,
        dec: DecisionCtx,
        invested_after: Units,
    ) {
        let slot = &mut self.seats[seat as usize];
        if st_u8 == 0 {
            slot.acted_pre = true;
        } else if st_u8 == 1 {
            slot.acted_flop = true;
        }
        if is_strict_ai {
            slot.hero_had_allin = true;
        }
        if !slot.first_dec_recorded {
            slot.first_dec_recorded = true;
            slot.first_dec_own_stack = own_stack_before;
            slot.first_dec_eff_stack = eff_stack_at_decision;
            slot.first_dec_eff_vpip = eff_stack_vpiped;
            slot.first_dec_pairwise = pairwise_eff_stack;
        }
        slot.decisions.push(dec);
        let st_i = st_u8 as usize;
        let hl = slot.hero_street_len[st_i] as usize;
        if hl < 8 {
            slot.hero_street_actions[st_i][hl] = act as u8;
            slot.hero_street_len[st_i] = (hl + 1) as u8;
        }
        slot.invested_so_far = invested_after;
    }

    #[inline]
    fn finalize_street(&mut self, _scratch: &mut HandScratch, seat_nth: &[u8; 16], last_nf: u16) {
        let mut m = self.target_mask;
        while m != 0 {
            let s = m.trailing_zeros() as usize;
            m &= m - 1;
            let slot = &mut self.seats[s];
            if !slot.early_stopped_on_fold {
                finalize_street_decisions(
                    &mut slot.decisions,
                    slot.dec_street_start,
                    seat_nth[s],
                    last_nf,
                );
                slot.dec_street_start = slot.decisions.len();
            }
        }
    }

    #[inline]
    fn on_fold_action(
        &mut self,
        scratch: &HandScratch,
        seat: u8,
        st_u8: u8,
        need_after_hero_fold: bool,
        seat_nth: &[u8; 16],
        last_nf: u16,
        seat_initial_known: &[bool; 16],
        seat_initial_stack: &[i64; 16],
        n_players: usize,
    ) -> bool {
        if seat >= 16 || (self.target_mask & (1u16 << seat)) == 0 {
            return false;
        }
        let s = seat as usize;
        let slot = &mut self.seats[s];
        slot.folded_on_street = st_u8;
        if !need_after_hero_fold && !slot.early_stopped_on_fold {
            finalize_street_decisions(
                &mut slot.decisions,
                slot.dec_street_start,
                seat_nth[s].saturating_add(1),
                last_nf,
            );
            slot.dec_street_start = slot.decisions.len();
            slot.early_stopped_on_fold = true;
            slot.fold_opener_seat = scratch.opener_seat;
            slot.fold_pfa_seat = scratch.pfa_seat;
            let (any_o, max_o) = compute_max_other_initial(
                s,
                n_players,
                seat_initial_known,
                seat_initial_stack,
            );
            slot.fold_any_other_initial = any_o;
            slot.fold_max_other_initial = max_o;
            self.active_targets_mask &= !(1u16 << s);
            return self.active_targets_mask == 0;
        }
        false
    }

    #[inline]
    fn on_vpip_call(&mut self, _scratch: &mut HandScratch, seat: u8) {
        if seat < 16 && (self.target_mask & (1u16 << seat)) != 0 {
            let slot = &mut self.seats[seat as usize];
            if !slot.early_stopped_on_fold {
                slot.vpip = true;
            }
        }
    }

    #[inline]
    fn on_vpip_pfr_aggr(&mut self, _scratch: &mut HandScratch, seat: u8) {
        if seat < 16 && (self.target_mask & (1u16 << seat)) != 0 {
            let slot = &mut self.seats[seat as usize];
            if !slot.early_stopped_on_fold {
                slot.vpip = true;
                slot.pfr = true;
            }
        }
    }

    #[inline]
    fn finish(
        &mut self,
        _scratch: &mut HandScratch,
        hand: &HandRec,
        opts: ReplayOpts,
        stopped_early: bool,
        street_started: &[bool; 4],
        seat_initial_known: &[bool; 16],
        seat_initial_stack: &[i64; 16],
        n_players: usize,
    ) {
        let mut m = self.target_mask;
        while m != 0 {
            let s = m.trailing_zeros() as usize;
            m &= m - 1;
            let slot = &mut self.seats[s];
            let slot_stopped = stopped_early || slot.early_stopped_on_fold;
            if hand.board_lens[0] >= 3 && slot.folded_on_street != 0 {
                slot.saw_flop = true;
            }
            if (!slot_stopped || opts.max_street >= 1)
                && hand.board_lens[0] >= 4
                && slot.folded_on_street > 1
            {
                slot.saw_turn = true;
            }
            if (!slot_stopped || opts.max_street >= 2)
                && hand.board_lens[0] >= 5
                && slot.folded_on_street > 2
            {
                slot.saw_river = true;
            }
            if !stopped_early && !slot.early_stopped_on_fold {
                for st_i in 1..=3usize {
                    if hand.board_lens[0] >= (st_i as u8) + 2 && !street_started[st_i] {
                        slot.hero_net_invested_at_street[st_i] =
                            slot.invested_so_far - slot.returned_so_far;
                    }
                }
            }
            if !slot.first_dec_recorded {
                slot.first_dec_own_stack = slot.starting_stack;
                slot.first_dec_eff_stack = slot.starting_stack;
                slot.first_dec_eff_vpip = slot.starting_stack;
                slot.first_dec_pairwise = slot.starting_stack;
            }
            let (any_other, max_other) =
                if !opts.need_after_hero_fold && slot.early_stopped_on_fold {
                    (slot.fold_any_other_initial, slot.fold_max_other_initial)
                } else {
                    compute_max_other_initial(s, n_players, seat_initial_known, seat_initial_stack)
                };
            slot.starting_eff_stack = if any_other {
                slot.starting_stack.min(max_other)
            } else {
                slot.starting_stack.min(slot.first_dec_eff_stack)
            };
        }
    }
}

/// Multi-seat hand replay buffer for full-pool scans (`Subject::AllPlayers` / `RoomFilter`).
/// Replays each hand's `EventV2Rec` stream ONCE across all matching seated players while preserving
/// exact 1:1 parity with [`HandScratch::replay_with_opts`].
pub(crate) struct MultiSeatScratch {
    pub(crate) scratch: HandScratch,
    seats: [SeatReplaySlot; 16],
}

impl MultiSeatScratch {
    pub(crate) fn new() -> Self {
        Self {
            scratch: HandScratch::new(),
            seats: std::array::from_fn(|_| SeatReplaySlot::new()),
        }
    }

    pub(crate) fn replay_hand_multi_seat(
        &mut self,
        hand: &HandRec,
        players: &[PlayerHandRec],
        events: &[EventV2Rec],
        opts: ReplayOpts,
    ) -> bool {
        if players.len() < 2 || events.is_empty() {
            return false;
        }
        let n_players = hand.n_players as usize;
        if n_players < 2 || n_players > 16 {
            return false;
        }
        let mut target_mask: u16 = 0;
        let dead_sb0 = (players[0].preflop_flags & pf_flags::DEAD_SB_HAND) != 0;
        for p in players {
            let s = p.seat_idx as usize;
            if s >= n_players {
                return false;
            }
            let bit = 1u16 << s;
            if (target_mask & bit) != 0 {
                return false;
            }
            if ((p.preflop_flags & pf_flags::DEAD_SB_HAND) != 0) != dead_sb0 {
                return false;
            }
            target_mask |= bit;
        }

        let mut pf_rank = [0u8; 16];
        let mut pf_rank_valid = false;
        if opts.need_seat_positions {
            let (sb_seat, bb_seat) = scan_blind_seats(events);
            // Rare 0-chip blind hands where seat positions anchor off hero_seat fall back cleanly.
            if (n_players == 2 && (bb_seat as usize) >= n_players)
                || ((bb_seat as usize) >= n_players && (sb_seat as usize) >= n_players)
            {
                return false;
            }
            let anchor = players
                .iter()
                .find(|p| canonical_hero_position(hand, p) != 0)
                .unwrap_or(&players[0]);
            let anchor_pos = canonical_hero_position(hand, anchor);
            if n_players == 2 {
                if anchor_pos != Position::Sb as u8 && anchor_pos != Position::Bb as u8 {
                    return false;
                }
                for p in players {
                    let cp = canonical_hero_position(hand, p);
                    if cp != Position::Sb as u8 && cp != Position::Bb as u8 {
                        return false;
                    }
                }
            }
            self.scratch.seat_positions = [0; 16];
            self.scratch.seat_positions[anchor.seat_idx as usize] = anchor_pos;
            infer_seat_positions(
                n_players,
                sb_seat,
                bb_seat,
                anchor.seat_idx,
                anchor_pos,
                dead_sb0,
                &mut self.scratch.seat_positions,
            );
            for p in players {
                let cp = canonical_hero_position(hand, p);
                if cp == 0 || self.scratch.seat_positions[p.seat_idx as usize] != cp {
                    return false;
                }
            }
            pf_rank_valid = init_pf_rank_from_positions(
                &self.scratch.seat_positions,
                n_players,
                bb_seat,
                anchor.seat_idx,
                anchor_pos,
                &mut pf_rank,
            );
        }

        self.scratch.reset_shared_for_replay(opts);
        for p in players {
            self.seats[p.seat_idx as usize].reset_for_player(p);
        }
        let mut sink = MultiSeatSink {
            seats: &mut self.seats,
            target_mask,
            active_targets_mask: target_mask,
        };
        replay_events_core(
            &mut self.scratch,
            &mut sink,
            hand,
            events,
            opts,
            &pf_rank,
            pf_rank_valid,
        );
        true
    }

    #[inline]
    pub(crate) fn with_seat_scratch<R, F: FnOnce(&HandScratch) -> R>(
        &mut self,
        seat_idx: u8,
        need_after_hero_fold: bool,
        f: F,
    ) -> R {
        let s = seat_idx as usize;
        let slot = &mut self.seats[s];
        std::mem::swap(&mut self.scratch.decisions, &mut slot.decisions);
        self.scratch.hero_street_actions = slot.hero_street_actions;
        self.scratch.hero_street_len = slot.hero_street_len;
        self.scratch.hero_net_invested_at_street = slot.hero_net_invested_at_street;
        self.scratch.acted_pre = slot.acted_pre;
        self.scratch.acted_flop = slot.acted_flop;
        self.scratch.vpip = slot.vpip;
        self.scratch.pfr = slot.pfr;
        self.scratch.saw_flop = slot.saw_flop;
        self.scratch.saw_turn = slot.saw_turn;
        self.scratch.saw_river = slot.saw_river;
        self.scratch.went_to_sd = slot.went_to_sd;
        self.scratch.is_walk = slot.is_walk;
        self.scratch.hero_had_allin = slot.hero_had_allin;
        self.scratch.hero_posted_straddle = slot.hero_posted_straddle;
        self.scratch.starting_eff_stack = slot.starting_eff_stack;
        self.scratch.first_dec_own_stack = slot.first_dec_own_stack;
        self.scratch.first_dec_eff_stack = slot.first_dec_eff_stack;
        self.scratch.first_dec_eff_vpip = slot.first_dec_eff_vpip;
        self.scratch.first_dec_pairwise = slot.first_dec_pairwise;
        let saved_opener = self.scratch.opener_seat;
        let saved_pfa = self.scratch.pfa_seat;
        if !need_after_hero_fold && slot.early_stopped_on_fold {
            self.scratch.opener_seat = slot.fold_opener_seat;
            self.scratch.pfa_seat = slot.fold_pfa_seat;
        }

        let out = f(&self.scratch);

        self.scratch.opener_seat = saved_opener;
        self.scratch.pfa_seat = saved_pfa;
        std::mem::swap(&mut self.scratch.decisions, &mut self.seats[s].decisions);
        out
    }

    /// Ultra-fast single-pass hand-flags-only replay for batches containing ONLY exact `Hand`-scope
    /// flag stats (`HANDS`, `VPIP`, `PFR`, `WTSD`, `WWSF`, `WSD`, `BB/100`, `EV BB/100`).
    /// Skips all `DecisionCtx`, `LineToken`, sizing, and position calculations while matching
    /// `HandScratch::replay_with_opts` bit-for-bit on every hand flag (`acted_pre`, `acted_flop`,
    /// `vpip`, `pfr`, `saw_flop`, `saw_turn`, `saw_river`, `went_to_sd`, `is_walk`, `n_street_start[1]`).
    pub(crate) fn replay_hand_flags_only(
        &mut self,
        hand: &HandRec,
        players: &[PlayerHandRec],
        events: &[EventV2Rec],
        max_street: u8,
    ) -> bool {
        if players.is_empty() {
            return false;
        }
        let n_players = hand.n_players as usize;
        if n_players == 0 || n_players > 16 {
            return false;
        }
        let mut target_mask: u16 = 0;
        for p in players {
            let s = p.seat_idx as usize;
            if s >= 16 {
                return false;
            }
            let bit = 1u16 << s;
            if (target_mask & bit) != 0 {
                return false;
            }
            target_mask |= bit;
            self.seats[s].reset_for_player(p);
        }

        let n_players_mask: u16 = if n_players >= 16 {
            u16::MAX
        } else {
            (1u16 << n_players).wrapping_sub(1)
        };
        self.scratch.decisions.clear();
        self.scratch.n_street_start = [0; 4];
        self.scratch.n_street_start[0] = hand.n_players;
        self.scratch.n_active_start = [0; 4];
        self.scratch.n_active_start[0] = hand.n_players;
        self.scratch.opener_seat = 0xFF;
        self.scratch.pfa_seat = 0xFF;

        let mut folded_mask: u16 = 0;
        let mut allin_mask: u16 = 0;
        let mut folded_on_pre_mask: u16 = 0;
        let mut folded_on_flop_mask: u16 = 0;
        let mut folded_on_turn_mask: u16 = 0;
        let mut seat_invested_so_far = [0 as Units; 16];
        let mut seat_returned_so_far = [0 as Units; 16];
        let mut cur_street = 0u8;
        let mut flop_started = false;
        let mut turn_started = false;
        let mut river_started = false;
        let mut stopped_early = false;

        for ev in events {
            let st_u8 = ev.street;
            if st_u8 == Street::Meta as u8 {
                continue;
            }
            let invalid_legacy_street = st_u8 < 4
                && (st_u8 < cur_street || (st_u8 > 0 && hand.board_lens[0] < st_u8 + 2));
            if st_u8 > max_street || invalid_legacy_street {
                if st_u8 > max_street && st_u8 < 4 {
                    stopped_early = true;
                }
                break;
            }
            if st_u8 < 4 && st_u8 != cur_street {
                cur_street = st_u8;
                let live_mask = n_players_mask & !folded_mask;
                if st_u8 == 1 && !flop_started {
                    flop_started = true;
                    self.scratch.n_street_start[1] = live_mask.count_ones() as u8;
                    self.scratch.n_active_start[1] = (live_mask & !allin_mask).count_ones() as u8;
                    let mut m = target_mask;
                    while m != 0 {
                        let ss = m.trailing_zeros() as usize;
                        m &= m - 1;
                        if (live_mask & (1u16 << ss)) != 0 {
                            self.seats[ss].saw_flop = true;
                        }
                        self.seats[ss].hero_net_invested_at_street[1] =
                            seat_invested_so_far[ss] - seat_returned_so_far[ss];
                    }
                } else if st_u8 == 2 && !turn_started {
                    turn_started = true;
                    let mut m = target_mask;
                    while m != 0 {
                        let ss = m.trailing_zeros() as usize;
                        m &= m - 1;
                        if (live_mask & (1u16 << ss)) != 0 {
                            self.seats[ss].saw_turn = true;
                        }
                        self.seats[ss].hero_net_invested_at_street[2] =
                            seat_invested_so_far[ss] - seat_returned_so_far[ss];
                    }
                } else if st_u8 == 3 && !river_started {
                    river_started = true;
                    let mut m = target_mask;
                    while m != 0 {
                        let ss = m.trailing_zeros() as usize;
                        m &= m - 1;
                        if (live_mask & (1u16 << ss)) != 0 {
                            self.seats[ss].saw_river = true;
                        }
                        self.seats[ss].hero_net_invested_at_street[3] =
                            seat_invested_so_far[ss] - seat_returned_so_far[ss];
                    }
                }
            }
            let seat = ev.actor_seat;
            if seat >= 16 {
                continue;
            }
            let s = seat as usize;
            let s_bit = 1u16 << s;
            let act = ActionKind::from_u8(ev.action);
            if act.is_post() {
                if act == ActionKind::PostStraddle && (target_mask & s_bit) != 0 {
                    self.seats[s].hero_posted_straddle = true;
                }
                if (ev.flags & ev_flags::STRICT_ALLIN) != 0
                    || (ev.own_stack_before - ev.amount).max(0) == 0
                {
                    allin_mask |= s_bit;
                }
                seat_invested_so_far[s] = ev.actor_invested_before + ev.amount;
                continue;
            }
            if act == ActionKind::UncalledReturn {
                seat_returned_so_far[s] += ev.amount;
                continue;
            }
            if !act.is_decision() || st_u8 >= 4 {
                continue;
            }
            if act == ActionKind::Fold
                && (ev.flags & ev_flags::SYNTHESIZED_FOLD) != 0
                && ((allin_mask & s_bit) != 0 || ev.own_stack_before == 0)
            {
                folded_mask |= s_bit;
                if st_u8 == 0 {
                    folded_on_pre_mask |= s_bit;
                } else if st_u8 == 1 {
                    folded_on_flop_mask |= s_bit;
                } else if st_u8 == 2 {
                    folded_on_turn_mask |= s_bit;
                }
                continue;
            }
            seat_invested_so_far[s] = ev.actor_invested_before + ev.amount;
            if (target_mask & s_bit) != 0 {
                let slot = &mut self.seats[s];
                if st_u8 == 0 {
                    slot.acted_pre = true;
                    if matches!(act, ActionKind::Call | ActionKind::Bet | ActionKind::Raise) {
                        slot.vpip = true;
                        if matches!(act, ActionKind::Bet | ActionKind::Raise) {
                            slot.pfr = true;
                        }
                    }
                } else if st_u8 == 1 && (slot.preflop_flags & pf_flags::SAW_FLOP) != 0 {
                    slot.acted_flop = true;
                }
                if (ev.flags & ev_flags::STRICT_ALLIN) != 0 {
                    slot.hero_had_allin = true;
                }
            }
            if (ev.flags & ev_flags::STRICT_ALLIN) != 0
                || (ev.own_stack_before - ev.amount).max(0) == 0
            {
                allin_mask |= s_bit;
            }
            if act == ActionKind::Fold {
                folded_mask |= s_bit;
                if st_u8 == 0 {
                    folded_on_pre_mask |= s_bit;
                } else if st_u8 == 1 {
                    folded_on_flop_mask |= s_bit;
                } else if st_u8 == 2 {
                    folded_on_turn_mask |= s_bit;
                }
            }
        }

        let mut m = target_mask;
        while m != 0 {
            let ss = m.trailing_zeros() as usize;
            m &= m - 1;
            let bit = 1u16 << ss;
            let slot = &mut self.seats[ss];
            if hand.board_lens[0] >= 3 && (folded_on_pre_mask & bit) == 0 {
                slot.saw_flop = true;
            }
            if (!stopped_early || max_street >= 1)
                && hand.board_lens[0] >= 4
                && ((folded_on_pre_mask | folded_on_flop_mask) & bit) == 0
            {
                slot.saw_turn = true;
            }
            if (!stopped_early || max_street >= 2)
                && hand.board_lens[0] >= 5
                && ((folded_on_pre_mask | folded_on_flop_mask | folded_on_turn_mask) & bit) == 0
            {
                slot.saw_river = true;
            }
            if !stopped_early {
                let net_inv = seat_invested_so_far[ss] - seat_returned_so_far[ss];
                if hand.board_lens[0] >= 3 && !flop_started {
                    slot.hero_net_invested_at_street[1] = net_inv;
                }
                if hand.board_lens[0] >= 4 && !turn_started {
                    slot.hero_net_invested_at_street[2] = net_inv;
                }
                if hand.board_lens[0] >= 5 && !river_started {
                    slot.hero_net_invested_at_street[3] = net_inv;
                }
            }
        }
        if !stopped_early && hand.board_lens[0] >= 3 && !flop_started {
            let live_mask = n_players_mask & !folded_mask;
            self.scratch.n_street_start[1] = live_mask.count_ones() as u8;
            self.scratch.n_active_start[1] = (live_mask & !allin_mask).count_ones() as u8;
        }
        true
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_seat_into(
        &mut self,
        batch: &CompiledBatch,
        hand: &HandRec,
        player: &PlayerHandRec,
        global_filter: &CompiledFilter,
        need_after_hero_fold: bool,
        fired: &mut [u32],
        line_cache: &mut [u32],
        fired_epoch: u32,
        accs: &mut [StatAccumulator],
    ) {
        self.with_seat_scratch(player.seat_idx, need_after_hero_fold, |scratch| {
            batch.eval_replayed_hand_into(
                hand,
                player,
                global_filter,
                scratch,
                fired,
                line_cache,
                fired_epoch,
                accs,
            );
        });
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_seat_into_fast<A: StatAccSink>(
        &mut self,
        batch: &CompiledBatch,
        hand: &HandRec,
        player: &PlayerHandRec,
        global_filter: &CompiledFilter,
        need_after_hero_fold: bool,
        state: &mut EvalState,
        accs: &mut [A],
        use_group_opps: bool,
    ) {
        self.with_seat_scratch(player.seat_idx, need_after_hero_fold, |scratch| {
            batch.eval_replayed_hand_into_fast(
                hand,
                player,
                global_filter,
                scratch,
                state,
                accs,
                use_group_opps,
            );
        });
    }
}

pub(crate) const POOL_NORMAL_SEG_MAX_PH: u64 = 450_000;
pub(crate) const POOL_EVENT_SUPERCHUNK_BLOCKS: usize = 64;

pub(crate) const ZERO_PLAYER_HAND_REC: PlayerHandRec = PlayerHandRec {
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
    hole_cards: [0; 6],
    flop_hand_class: 0,
    turn_hand_class: 0,
    river_hand_class: 0,
    _pad: [0; 3],
};

#[inline]
pub(crate) fn next_fired_epoch(epoch: &mut u32, fired: &mut [u32], line_cache: &mut [u32]) -> u32 {
    *epoch = epoch.wrapping_add(1);
    if *epoch >= 0x3FFF_FFFF {
        fired.fill(0);
        line_cache.fill(0);
        *epoch = 1;
    }
    *epoch
}

#[inline]
pub(crate) fn slice_block_events<'a>(
    ev_buf: &'a [EventV2Rec],
    ev_len: usize,
    base_ev_off: u64,
    hand: &HandRec,
) -> Option<&'a [EventV2Rec]> {
    let rs = hand.event_offset.checked_sub(base_ev_off)? as usize;
    let re = rs.checked_add(hand.event_count as usize)?;
    ev_buf.get(..ev_len)?.get(rs..re)
}

/// Reusable sparse-to-dense event block reader with 64-block v2 super-chunk caching.
pub(crate) struct EventSuperchunkCursor<'a> {
    seg: &'a SegmentReader,
    is_v2: bool,
    cur_blk: Option<(usize, u64, usize)>,
    super_window: Option<(usize, usize, u64, usize)>,
    ev_raw_buf: Vec<u8>,
    ev_buf: Vec<EventV2Rec>,
    fallback_evs: Vec<EventV2Rec>,
}

impl<'a> EventSuperchunkCursor<'a> {
    #[inline]
    pub(crate) fn new(seg: &'a SegmentReader) -> Self {
        Self {
            seg,
            is_v2: seg.is_v2(),
            cur_blk: None,
            super_window: None,
            ev_raw_buf: Vec::new(),
            ev_buf: Vec::new(),
            fallback_evs: Vec::new(),
        }
    }

    pub(crate) fn read_for_hand<F>(
        &mut self,
        hand: &HandRec,
        hand_local_idx: u32,
        remaining_after: usize,
        last_b_idx: usize,
        poll_abort: F,
    ) -> Result<&[EventV2Rec]>
    where
        F: Fn() -> bool,
    {
        if hand.event_count == 0 {
            return Ok(&[]);
        }
        if !self.is_v2 {
            return Ok(self.seg.hand_events(hand));
        }
        let b_idx = self.seg.event_block_for_hand_idx(hand_local_idx);
        if self.cur_blk.is_none_or(|(b, _, _)| b != b_idx) {
            if poll_abort() {
                return Err(StatsError::Cancelled);
            }
            let in_window = self
                .super_window
                .is_some_and(|(s, e, _, _)| b_idx >= s && b_idx < e);
            let loaded = if in_window {
                let (_, _, base_off, raw_len) = self.super_window.unwrap();
                self.seg.decompress_event_block_from_superchunk(
                    b_idx,
                    base_off,
                    &self.ev_raw_buf[..raw_len],
                    &mut self.ev_buf,
                )?
            } else if remaining_after >= 4 && last_b_idx > b_idx {
                let span_blocks = (last_b_idx - b_idx + 1).min(POOL_EVENT_SUPERCHUNK_BLOCKS);
                if let Some((actual_end, base_off, raw_len)) =
                    self.seg
                        .read_event_superchunk_raw(b_idx, span_blocks, &mut self.ev_raw_buf)?
                {
                    if b_idx < actual_end {
                        self.super_window = Some((b_idx, actual_end, base_off, raw_len));
                        self.seg.decompress_event_block_from_superchunk(
                            b_idx,
                            base_off,
                            &self.ev_raw_buf[..raw_len],
                            &mut self.ev_buf,
                        )?
                    } else {
                        self.super_window = None;
                        self.seg.read_event_block_into(b_idx, &mut self.ev_buf)?
                    }
                } else {
                    self.super_window = None;
                    self.seg.read_event_block_into(b_idx, &mut self.ev_buf)?
                }
            } else {
                self.super_window = None;
                self.seg.read_event_block_into(b_idx, &mut self.ev_buf)?
            };
            self.cur_blk = loaded.map(|(_, _, boff, len)| (b_idx, boff, len));
        }
        if let Some((_, boff, elen)) = self.cur_blk {
            if let Some(slice) = slice_block_events(&self.ev_buf, elen, boff, hand) {
                return Ok(slice);
            }
            self.fallback_evs = self.seg.read_hand_events(hand)?;
            Ok(&self.fallback_evs)
        } else {
            Ok(&[])
        }
    }

    #[inline]
    pub(crate) fn read_hand<F>(
        &mut self,
        hand: &HandRec,
        hand_local_idx: u32,
        poll_abort: F,
    ) -> Result<&[EventV2Rec]>
    where
        F: Fn() -> bool,
    {
        let last_b_idx = if self.is_v2 {
            self.seg.event_block_count().saturating_sub(1)
        } else {
            0
        };
        let remaining_after = self.seg.hands().len().saturating_sub(hand_local_idx as usize + 1);
        self.read_for_hand(hand, hand_local_idx, remaining_after, last_b_idx, poll_abort)
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn eval_hand_targets_into_fast<A: StatAccSink>(
    batch: &CompiledBatch,
    hand: &HandRec,
    targets: &[PlayerHandRec],
    ev_slice: &[EventV2Rec],
    global_filter: &CompiledFilter,
    replay_opts: ReplayOpts,
    multi: &mut MultiSeatScratch,
    state: &mut EvalState,
    accs: &mut [A],
) {
    if !A::NEEDS_EXTENDED
        && batch.simple_hand_flags_only
        && !global_filter.has_any_stack_filter
        && !ev_slice.is_empty()
        && multi.replay_hand_flags_only(hand, targets, ev_slice, replay_opts.max_street)
    {
        for rec in targets {
            multi.eval_seat_into_fast(
                batch,
                hand,
                rec,
                global_filter,
                false,
                state,
                accs,
                true,
            );
        }
        return;
    }
    if targets.len() >= 2 && multi.replay_hand_multi_seat(hand, targets, ev_slice, replay_opts) {
        for rec in targets {
            multi.eval_seat_into_fast(
                batch,
                hand,
                rec,
                global_filter,
                replay_opts.need_after_hero_fold,
                state,
                accs,
                true,
            );
        }
    } else {
        for rec in targets {
            batch.eval_hand_into_fast(
                hand,
                rec,
                ev_slice,
                global_filter,
                &mut multi.scratch,
                state,
                accs,
            );
        }
    }
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
#[inline]
fn eval_hand_targets_into(
    batch: &CompiledBatch,
    hand: &HandRec,
    targets: &[PlayerHandRec],
    ev_slice: &[EventV2Rec],
    global_filter: &CompiledFilter,
    replay_opts: ReplayOpts,
    multi: &mut MultiSeatScratch,
    fired: &mut [u32],
    line_cache: &mut [u32],
    epoch: &mut u32,
    accs: &mut [StatAccumulator],
) {
    if targets.len() >= 2 && multi.replay_hand_multi_seat(hand, targets, ev_slice, replay_opts) {
        for rec in targets {
            let ep = next_fired_epoch(epoch, fired, line_cache);
            multi.eval_seat_into(
                batch,
                hand,
                rec,
                global_filter,
                replay_opts.need_after_hero_fold,
                fired,
                line_cache,
                ep,
                accs,
            );
        }
    } else {
        for rec in targets {
            let ep = next_fired_epoch(epoch, fired, line_cache);
            batch.eval_hand_into_cached(
                hand,
                rec,
                ev_slice,
                global_filter,
                &mut multi.scratch,
                fired,
                line_cache,
                ep,
                accs,
            );
        }
    }
}

#[inline]
fn scan_blind_seats(events: &[EventV2Rec]) -> (u8, u8) {
    let mut sb_seat = 0xFFu8;
    let mut bb_seat = 0xFFu8;
    for ev in events {
        if ev.street == Street::Meta as u8 {
            continue;
        }
        let a = ActionKind::from_u8(ev.action);
        if a == ActionKind::PostSb && sb_seat == 0xFF && ev.actor_seat < 16 {
            sb_seat = ev.actor_seat;
        } else if a == ActionKind::PostBb && bb_seat == 0xFF && ev.actor_seat < 16 {
            bb_seat = ev.actor_seat;
        } else if ev.street > 0 || a.is_decision() {
            break;
        }
    }
    (sb_seat, bb_seat)
}

impl HandScratch {
    #[inline]
    fn reset_shared_for_replay(&mut self, opts: ReplayOpts) {
        if opts.line_mask != 0 {
            for s in 0..4 {
                if (opts.line_mask & (1u8 << s)) != 0 {
                    self.street_tokens[s].clear();
                }
            }
            if (opts.line_mask & (1u8 << 4)) != 0 {
                self.all_tokens.clear();
            }
        }
        self.first_bettor = [0xFF; 4];
        self.nb_street = [0; 4];
        self.aggr_count_street = [0; 4];
        self.n_street_start = [0; 4];
        self.n_active_start = [0; 4];
        self.street_initial_pot = [0; 4];
        self.pfa_seat = 0xFF;
        self.opener_seat = 0xFF;
        self.open_to_units = 0;
        self.open_first_in = None;
        self.pf_raises = 0;
        self.n_limpers_total = 0;
    }

    pub fn replay_with_opts(
        &mut self,
        hand: &HandRec,
        player: &PlayerHandRec,
        events: &[EventV2Rec],
        opts: ReplayOpts,
    ) {
        self.reset_shared_for_replay(opts);
        self.decisions.clear();
        self.hero_street_len = [0; 4];
        self.hero_net_invested_at_street = [0; 4];
        self.acted_pre = false;
        self.acted_flop = false;
        self.vpip = false;
        self.pfr = false;
        self.saw_flop = (player.preflop_flags & pf_flags::SAW_FLOP) != 0;
        self.saw_turn = (player.preflop_flags & pf_flags::SAW_TURN) != 0;
        self.saw_river = (player.preflop_flags & pf_flags::SAW_RIVER) != 0;
        self.went_to_sd = (player.preflop_flags & pf_flags::WENT_TO_SD) != 0;
        self.is_walk = (player.preflop_flags & pf_flags::BB_WALK) != 0;
        self.hero_had_allin = (player.preflop_flags & pf_flags::HAD_ALLIN) != 0;
        self.hero_posted_straddle = (player.preflop_flags & pf_flags::POSTED_STRADDLE) != 0;

        let hero_seat = player.seat_idx;
        let hero_canon_pos = canonical_hero_position(hand, player);
        let n_players = (hand.n_players as usize).min(16);

        let mut pf_rank = [0u8; 16];
        let mut pf_rank_valid = false;
        if opts.need_seat_positions {
            self.seat_positions = [0; 16];
            if (hero_seat as usize) < 16 {
                self.seat_positions[hero_seat as usize] = hero_canon_pos;
            }
            let (sb_seat, bb_seat) = scan_blind_seats(events);
            let dead_sb = (player.preflop_flags & pf_flags::DEAD_SB_HAND) != 0;
            infer_seat_positions(
                n_players,
                sb_seat,
                bb_seat,
                hero_seat,
                hero_canon_pos,
                dead_sb,
                &mut self.seat_positions,
            );
            pf_rank_valid = init_pf_rank_from_positions(
                &self.seat_positions,
                n_players,
                bb_seat,
                hero_seat,
                hero_canon_pos,
                &mut pf_rank,
            );
        }

        let mut sink = SingleSeatSink {
            player,
            hero_seat,
            invested_so_far: 0,
            returned_so_far: 0,
            first_dec_recorded: false,
            hero_folded_on_street: 0xFF,
            dec_street_start: 0,
        };
        replay_events_core(self, &mut sink, hand, events, opts, &pf_rank, pf_rank_valid);
    }
}

fn replay_events_core<S: ReplaySink>(
    scratch: &mut HandScratch,
    sink: &mut S,
    hand: &HandRec,
    events: &[EventV2Rec],
    opts: ReplayOpts,
    pf_rank: &[u8; 16],
    pf_rank_valid: bool,
) {
    let n_players = (hand.n_players as usize).min(16);
    let mut folded = [false; 16];
    let mut allin = [false; 16];
    let mut allin_before_street = [false; 16];
    let mut vpiped = [false; 16];
    let mut straddle_seats_mask: u16 = 0;
    let mut seat_stack = [0i64; 16];
    let mut seat_stack_known = [false; 16];
    let mut seat_initial_stack = [0i64; 16];
    let mut seat_initial_known = [false; 16];
    let mut seat_street_bet = [0i64; 16];
    let mut seat_raise_level = [0u8; 16];
    let mut seat_acted_street = [false; 16];
    let mut seat_acted_bet = [-1i64; 16];
    let mut seat_nth = [0u8; 16];
    let mut seat_prev_flags = [0u8; 16];
    let mut street_nonfold_cnt = [0u8; 4];
    let mut street_has_nonfold = false;

    sink.seed_stacks(
        &mut seat_stack,
        &mut seat_stack_known,
        &mut seat_initial_stack,
        &mut seat_initial_known,
    );

    let mut cur_street = 0u8;
    let mut cur_bet: Units = 0;
    let mut last_full_inc: Units = hand.bb_units.max(1);
    let mut full_level: Units = hand.bb_units;
    let mut n_bets: u8 = 0;
    let mut n_callers: u8 = 0;
    let mut n_checked: u8 = 0;
    let mut n_short: u8 = 0;
    let mut had_raise_on_street = false;
    let mut aggr_seat: u8 = 0xFF;
    let mut full_aggr_seat: u8 = 0xFF;
    let mut aggr_eff_allin = false;
    let mut aggr_h2n_allin = false;
    let mut aggr_bet_eff: Units = 0;
    let mut aggr_pot_before: Units = 0;
    let mut facing_aggr_bet_eff: Units = 0;
    let mut facing_aggr_pot_before: Units = 0;
    let mut facing_aggr_prev_bet: Units = 0;
    let mut facing_aggr_total_bet: Units = 0;
    let mut facing_aggr_to_call: Units = 0;
    let mut facing_aggr_eff_new_bet: Units = 0;
    let mut facing_aggr_is_raise = false;
    let mut short_last = false;
    let mut street_started = [false; 4];
    street_started[0] = true;
    scratch.n_street_start[0] = hand.n_players;
    scratch.n_active_start[0] = hand.n_players;

    let mut all_tok_street_start: usize = 0;
    let mut last_nonfold_ev_idx: u16 = u16::MAX;
    let mut street_finalized = false;
    let mut stopped_early = false;
    let mut running_pot: Units = 0;

    for (ev_idx, ev) in events.iter().enumerate() {
        let st_u8 = ev.street;
        let act = ActionKind::from_u8(ev.action);
        if st_u8 == Street::Meta as u8 {
            if act == ActionKind::UncalledReturn {
                running_pot = (ev.pot_before - ev.amount).max(0);
            }
            continue;
        }
        let invalid_legacy_street =
            st_u8 < 4 && (st_u8 < cur_street || (st_u8 > 0 && hand.board_lens[0] < st_u8 + 2));
        if st_u8 > opts.max_street || invalid_legacy_street {
            if cur_street < 4 {
                scratch.nb_street[cur_street as usize] = n_bets;
                sink.finalize_street(scratch, &seat_nth, last_nonfold_ev_idx);
                if opts.line_mask != 0 {
                    finalize_street_tokens(
                        &mut scratch.street_tokens[cur_street as usize],
                        &mut scratch.all_tokens,
                        all_tok_street_start,
                        &seat_nth,
                    );
                }
                street_finalized = true;
            }
            if st_u8 > opts.max_street && st_u8 < 4 {
                stopped_early = true;
            }
            break;
        }
        let seat = ev.actor_seat;

        if st_u8 < 4 && st_u8 != cur_street {
            scratch.nb_street[cur_street as usize] = n_bets;
            sink.finalize_street(scratch, &seat_nth, last_nonfold_ev_idx);
            last_nonfold_ev_idx = u16::MAX;
            if opts.line_mask != 0 {
                finalize_street_tokens(
                    &mut scratch.street_tokens[cur_street as usize],
                    &mut scratch.all_tokens,
                    all_tok_street_start,
                    &seat_nth,
                );
                all_tok_street_start = scratch.all_tokens.len();
            }
            cur_street = st_u8;
            cur_bet = 0;
            last_full_inc = hand.bb_units.max(1);
            full_level = 0;
            n_bets = 0;
            n_callers = 0;
            n_checked = 0;
            n_short = 0;
            had_raise_on_street = false;
            aggr_seat = 0xFF;
            full_aggr_seat = 0xFF;
            aggr_eff_allin = false;
            aggr_h2n_allin = false;
            aggr_bet_eff = 0;
            aggr_pot_before = 0;
            facing_aggr_bet_eff = 0;
            facing_aggr_pot_before = 0;
            facing_aggr_prev_bet = 0;
            facing_aggr_total_bet = 0;
            facing_aggr_to_call = 0;
            facing_aggr_eff_new_bet = 0;
            facing_aggr_is_raise = false;
            short_last = false;
            seat_street_bet = [0; 16];
            seat_acted_street = [false; 16];
            seat_acted_bet = [-1i64; 16];
            seat_nth = [0; 16];
            seat_prev_flags = [0; 16];
            allin_before_street = allin;
            street_has_nonfold = false;

            let st_i = cur_street as usize;
            if !street_started[st_i] {
                street_started[st_i] = true;
                let mut live_cnt = 0u8;
                let mut act_cnt = 0u8;
                for s in 0..n_players {
                    if !folded[s] {
                        live_cnt += 1;
                        if !allin[s] {
                            act_cnt += 1;
                        }
                    }
                }
                scratch.n_street_start[st_i] = live_cnt;
                scratch.n_active_start[st_i] = act_cnt;
                scratch.street_initial_pot[st_i] = if ev.street_initial_pot > 0 {
                    ev.street_initial_pot
                } else {
                    ev.pot_before
                };
                sink.on_street_enter(scratch, st_i, &folded);
            }
        }

        if seat >= 16 {
            if act == ActionKind::SplashDrop {
                running_pot = ev.pot_before;
            }
            continue;
        }
        running_pot = ev.pot_before;
        let s = seat as usize;

        if !seat_initial_known[s] {
            seat_initial_stack[s] = ev.own_stack_before + ev.actor_invested_before;
            seat_initial_known[s] = true;
        }
        seat_stack[s] = ev.own_stack_before;
        seat_stack_known[s] = true;

        if act.is_post() {
            running_pot = ev.pot_before + ev.amount;
            seat_stack[s] = (ev.own_stack_before - ev.amount).max(0);
            if matches!(
                act,
                ActionKind::PostSb
                    | ActionKind::PostBb
                    | ActionKind::PostStraddle
                    | ActionKind::PostAutoAllin
            ) {
                seat_street_bet[s] = ev.total_street_bet;
                if ev.total_street_bet > cur_bet {
                    cur_bet = ev.total_street_bet;
                    full_level = cur_bet;
                }
            }
            if act == ActionKind::PostStraddle {
                straddle_seats_mask |= 1u16 << s;
            }
            if (ev.flags & ev_flags::STRICT_ALLIN) != 0 || seat_stack[s] == 0 {
                allin[s] = true;
            }
            sink.on_post(
                scratch,
                seat,
                ev.actor_invested_before + ev.amount,
                act == ActionKind::PostStraddle,
            );
            continue;
        }

        if act == ActionKind::UncalledReturn {
            running_pot = (ev.pot_before - ev.amount).max(0);
            seat_stack[s] = ev.own_stack_before + ev.amount;
            sink.on_uncalled_return(seat, ev.amount);
            continue;
        }

        if !act.is_decision() || st_u8 >= 4 {
            continue;
        }
        if act == ActionKind::Fold
            && (ev.flags & ev_flags::SYNTHESIZED_FOLD) != 0
            && (allin[s] || ev.own_stack_before == 0)
        {
            folded[s] = true;
            sink.on_synthesized_fold(seat, st_u8);
            continue;
        }

        let st = Street::from_u8(st_u8);
        let st_i = st_u8 as usize;
        let to_call = (cur_bet - seat_street_bet[s]).max(0);
        let is_strict_ai = (ev.flags & ev_flags::STRICT_ALLIN) != 0;
        let mut is_h2n_ai = (ev.flags & ev_flags::H2N_ALLIN_15BB) != 0;
        let mut is_eff_ai = (ev.flags & ev_flags::EFFECTIVE_ALLIN) != 0 || is_strict_ai;
        let mut other_active_opps = 0u8;
        for j in 0..n_players {
            if j != s && !folded[j] && !allin[j] {
                other_active_opps += 1;
            }
        }
        let call_is_strict_eff_allin = to_call > 0
            && (ev.own_stack_before <= to_call
                || ev.eff_stack_at_decision <= to_call
                || other_active_opps == 0);
        let call_is_h2n_allin = call_is_strict_eff_allin
            || (to_call > 0
                && aggr_h2n_allin
                && (ev.eff_stack_at_decision - to_call) <= (hand.bb_units * 3) / 2);
        if act == ActionKind::Call {
            if call_is_strict_eff_allin {
                is_eff_ai = true;
            }
            if call_is_h2n_allin {
                is_h2n_ai = true;
            }
        }
        let (dec_is_ip_all, dec_is_oop_all, dec_is_ip_vpiped, dec_is_oop_vpiped) =
            if pf_rank_valid && s < n_players {
                let my_r = pf_rank[s];
                let mut any_opp = false;
                let mut all_before = true;
                let mut all_after = true;
                let mut any_vpip = false;
                let mut all_vpip_before = true;
                let mut all_vpip_after = true;
                for j in 0..n_players {
                    if j == s || folded[j] {
                        continue;
                    }
                    if !allin_before_street[j] {
                        any_opp = true;
                        if pf_rank[j] > my_r {
                            all_before = false;
                        }
                        if pf_rank[j] < my_r {
                            all_after = false;
                        }
                    }
                    if vpiped[j] {
                        any_vpip = true;
                        if pf_rank[j] > my_r {
                            all_vpip_before = false;
                        }
                        if pf_rank[j] < my_r {
                            all_vpip_after = false;
                        }
                    }
                }
                (
                    any_opp && all_before,
                    any_opp && all_after,
                    any_vpip && all_vpip_before,
                    any_vpip && all_vpip_after,
                )
            } else {
                let ip = (ev.flags & ev_flags::IS_IP_ALL) != 0;
                let oop = (ev.flags & ev_flags::IS_OOP_ALL) != 0;
                (ip, oop, ip, oop)
            };
        let eff_amt_for_ev = if ev.effective_amount > 0 {
            ev.effective_amount
        } else {
            ev.amount
        };
        let is_aggr_act = matches!(act, ActionKind::Bet | ActionKind::Raise);
        if is_aggr_act {
            let eff_rem_after = (ev.eff_stack_at_decision - eff_amt_for_ev).max(0);
            if eff_rem_after <= (hand.bb_units * 3) / 2 {
                is_h2n_ai = true;
            }
        }
        let effective_total_street_bet = seat_street_bet[s] + eff_amt_for_ev;
        let first_in_pre =
            st_u8 == 0 && n_bets == 0 && n_callers == 0 && n_checked == 0 && seat_nth[s] == 0;
        let raise_inc = (ev.total_street_bet - cur_bet).max(0);
        let is_incomplete_ai = (ev.flags & ev_flags::INCOMPLETE_ALLIN) != 0
            || (act == ActionKind::Raise
                && is_strict_ai
                && raise_inc < last_full_inc
                && !first_in_pre);
        let is_full_raise = is_aggr_act && !is_incomplete_ai;

        if sink.wants_decision(seat, st_u8) {
            let own_total_street = ev.own_stack_before + seat_street_bet[s];
            let eff_total_street = ev.eff_stack_at_decision + seat_street_bet[s];
            let eff_total_street_vpiped = ev.eff_stack_vpiped + seat_street_bet[s];
            let remaining_after = (ev.own_stack_before - ev.amount).max(0);

            let pairwise_eff_stack = if ev.players_in_pot <= 2 {
                ev.eff_stack_at_decision
            } else if aggr_seat < 16 && aggr_seat != seat && seat_stack_known[aggr_seat as usize] {
                let opp_s = aggr_seat as usize;
                let opp_eff = seat_stack[opp_s] + (seat_street_bet[opp_s] - seat_street_bet[s]).max(0);
                ev.own_stack_before.min(opp_eff)
            } else if scratch.pfa_seat < 16
                && scratch.pfa_seat != seat
                && !folded[scratch.pfa_seat as usize]
                && seat_stack_known[scratch.pfa_seat as usize]
            {
                let opp_s = scratch.pfa_seat as usize;
                let opp_eff = seat_stack[opp_s] + (seat_street_bet[opp_s] - seat_street_bet[s]).max(0);
                ev.own_stack_before.min(opp_eff)
            } else {
                ev.eff_stack_at_decision
            };

            let (hero_net_inv_before, ev_net_u, net_u) =
                sink.hero_net_inv_and_ev(seat, ev.actor_invested_before);
            let ev_from_node_units = if act == ActionKind::Fold {
                0
            } else {
                ev_net_u + hero_net_inv_before
            };
            let net_from_node_units = if act == ActionKind::Fold {
                0
            } else {
                net_u + hero_net_inv_before
            };

            let hu_opp_pos = if scratch.n_street_start[st_i] == 2 {
                let mut op = 0u8;
                for j in 0..n_players {
                    if j != s && !folded[j] {
                        op = scratch.seat_positions[j];
                        break;
                    }
                }
                op
            } else {
                0
            };

            let min_raise_inc = last_full_inc.max(hand.bb_units.max(1));
            let min_raise_add = if cur_bet == 0 {
                hand.bb_units.max(1)
            } else {
                to_call + min_raise_inc
            };
            let mut raise_avail = (ev.flags & ev_flags::RAISE_AVAIL) != 0;
            let mut nai_raise_avail = (ev.flags & ev_flags::RAISE_NONALLIN_AVAIL) != 0;
            if !raise_avail
                && n_short >= 2
                && seat_acted_bet[s] >= 0
                && (cur_bet - seat_acted_bet[s]) >= min_raise_inc
                && ev.eff_stack_at_decision > to_call
            {
                raise_avail = true;
                if ev.eff_stack_at_decision > min_raise_add {
                    nai_raise_avail = true;
                }
            }
            let full_raise_avail = raise_avail && ev.own_stack_before >= min_raise_add;

            let dec = DecisionCtx {
                event_idx: ev_idx.min(u16::MAX as usize) as u16,
                street: st,
                action: act,
                ev_flags: ev.flags,
                nth: seat_nth[s],
                n_bets,
                n_callers,
                n_checked,
                n_short,
                n_limpers: scratch.n_limpers_total,
                n_street: scratch.n_street_start[st_i],
                n_street_active: scratch.n_active_start[st_i],
                n_active_with_chips: ev.active_players_with_chips,
                n_left: ev.players_in_pot,
                hero_pf_raise_level: seat_raise_level[s],
                aggr_pos: if aggr_seat < 16 {
                    scratch.seat_positions[aggr_seat as usize]
                } else {
                    0
                },
                hu_opp_pos,
                aggr_allin: aggr_seat < 16 && allin[aggr_seat as usize],
                aggr_is_pfa: full_aggr_seat != 0xFF && full_aggr_seat == scratch.pfa_seat,
                pfa_in: scratch.pfa_seat < 16 && !folded[scratch.pfa_seat as usize],
                pfa_before: scratch.pfa_seat < 16 && seat_acted_street[scratch.pfa_seat as usize],
                pfa_allin: scratch.pfa_seat < 16 && allin[scratch.pfa_seat as usize],
                unopened: first_in_pre,
                had_raise_on_street,
                is_last_for_hero_on_street: false,
                is_last_nonfold_on_street: false,
                is_ip_all: dec_is_ip_all,
                is_oop_all: dec_is_oop_all,
                is_ip_vpiped: dec_is_ip_vpiped,
                is_oop_vpiped: dec_is_oop_vpiped,
                strict_allin: is_strict_ai,
                h2n_allin: is_h2n_ai,
                eff_allin: is_eff_ai,
                full_raise: is_full_raise,
                incomplete_allin: is_incomplete_ai,
                raise_avail,
                nai_raise_avail,
                full_raise_avail,
                call_is_allin: call_is_strict_eff_allin,
                call_is_h2n_allin,
                facing_allin: to_call > 0
                    && ((ev.flags & ev_flags::FACING_ALLIN) != 0
                        || (aggr_seat < 16 && allin[aggr_seat as usize])
                        || aggr_eff_allin
                        || call_is_strict_eff_allin),
                facing_h2n_allin: to_call > 0
                    && ((ev.flags & ev_flags::FACING_ALLIN) != 0
                        || (aggr_seat < 16 && allin[aggr_seat as usize])
                        || aggr_eff_allin
                        || aggr_h2n_allin
                        || call_is_h2n_allin),
                facing_short_allin: to_call > 0 && short_last,
                hero_prev_flags: seat_prev_flags[s],
                street_nonfold_tok_end: street_nonfold_cnt[st_i],
                street_tok_end: scratch.street_tokens[st_i].len(),
                all_tok_end: scratch.all_tokens.len(),
                time_ms: ev.time_ms,
                own_stack_before: ev.own_stack_before,
                eff_stack_at_decision: ev.eff_stack_at_decision,
                eff_stack_vpiped: ev.eff_stack_vpiped,
                pairwise_eff_stack,
                own_total_street,
                eff_total_street,
                eff_total_street_vpiped,
                remaining_after,
                pot_before: ev.pot_before,
                street_initial_pot: ev.street_initial_pot,
                to_call,
                amount: ev.amount,
                effective_amount: ev.effective_amount,
                total_street_bet: ev.total_street_bet,
                effective_total_street_bet,
                facing_bet_before: cur_bet,
                prev_bet_increment: ev.prev_bet_increment,
                aggr_bet_eff,
                aggr_pot_before,
                facing_aggr_bet_eff,
                facing_aggr_pot_before,
                facing_aggr_prev_bet,
                facing_aggr_total_bet,
                facing_aggr_to_call,
                facing_aggr_eff_new_bet,
                facing_aggr_is_raise,
                actor_net_invested_before: hero_net_inv_before,
                ev_from_node_units,
                net_from_node_units,
                size_to_pot_bp_cached: f64::NAN,
            };
            sink.push_decision(
                scratch,
                seat,
                st_u8,
                act,
                is_strict_ai,
                ev.own_stack_before,
                ev.eff_stack_at_decision,
                ev.eff_stack_vpiped,
                pairwise_eff_stack,
                dec,
                ev.actor_invested_before + ev.amount,
            );
        }

        let want_st_tok = (opts.line_mask & (1u8 << st_i)) != 0;
        let want_all_tok = (opts.line_mask & (1u8 << 4)) != 0;
        let want_fold_tok = (opts.line_mask & (1u8 << 6)) != 0;
        if (act != ActionKind::Fold || want_fold_tok) && (want_st_tok || want_all_tok) {
            let mut tflags = 0u16;
            if act == ActionKind::Fold {
                tflags |= TOK_IS_FOLD;
            }
            if seat_nth[s] == 0 {
                tflags |= TOK_FIRST_FOR_ACTOR;
            }
            if !street_has_nonfold {
                tflags |= TOK_FIRST_ON_STREET;
            }
            if had_raise_on_street {
                tflags |= TOK_PRIOR_RAISE;
            }
            if is_strict_ai {
                tflags |= TOK_STRICT_ALLIN;
            }
            if is_h2n_ai {
                tflags |= TOK_H2N_ALLIN;
            }
            if is_eff_ai {
                tflags |= TOK_EFF_ALLIN;
            }
            if is_full_raise {
                tflags |= TOK_FULL_RAISE;
            }
            if dec_is_ip_all {
                tflags |= TOK_IS_IP_ALL;
            }
            if dec_is_oop_all {
                tflags |= TOK_IS_OOP_ALL;
            }
            if dec_is_ip_vpiped {
                tflags |= TOK_IS_IP_VPIPED;
            }
            if dec_is_oop_vpiped {
                tflags |= TOK_IS_OOP_VPIPED;
            }
            if (straddle_seats_mask & (1u16 << s)) != 0 {
                tflags |= TOK_POSTED_STRADDLE;
            }
            let (sz_bp, sz_init_bp, sz_prev_bp, amt_bb_x100, own_st_x100, eff_st_x100, bet_eff_bp) =
                if (opts.line_mask & (1u8 << 5)) != 0 && act != ActionKind::Fold {
                    let bb_u = hand.bb_units.max(1) as i128;
                    let eff_amt = eff_amt_for_ev;
                    let sz_pot = if is_aggr_act {
                        ratio_bp(eff_amt, ev.pot_before)
                            .unwrap_or(0)
                            .clamp(i32::MIN as i64, i32::MAX as i64) as i32
                    } else {
                        0
                    };
                    let sz_init = if is_aggr_act {
                        let denom = if ev.street_initial_pot > 0 {
                            ev.street_initial_pot
                        } else if st_u8 == 0 {
                            ev.pot_before
                        } else {
                            0
                        };
                        if denom > 0 {
                            (eff_amt as f64 / denom as f64) as f32
                        } else {
                            0.0f32
                        }
                    } else {
                        0.0f32
                    };
                    let sz_prev = if is_aggr_act {
                        if cur_bet > 0 {
                            let denom = if st_u8 == 0 && n_bets == 0 {
                                cur_bet.max(hand.bb_units.max(1))
                            } else {
                                cur_bet
                            };
                            ratio_bp(ev.total_street_bet, denom)
                                .unwrap_or(0)
                                .clamp(i32::MIN as i64, i32::MAX as i64)
                                as i32
                        } else if st_u8 == 0 {
                            ratio_bp(ev.total_street_bet, hand.bb_units.max(1))
                                .unwrap_or(0)
                                .clamp(i32::MIN as i64, i32::MAX as i64)
                                as i32
                        } else {
                            0
                        }
                    } else {
                        0
                    };
                    let amt_for_bb = if act == ActionKind::Raise {
                        effective_total_street_bet
                    } else {
                        eff_amt
                    };
                    let to_bb_x100 = |u: Units| -> i32 {
                        let v = u.max(0) as i128;
                        ((v * 100 + (bb_u / 2)) / bb_u).clamp(i32::MIN as i128, i32::MAX as i128)
                            as i32
                    };
                    let bet_to_eff = if is_aggr_act && ev.eff_stack_at_decision > 0 {
                        ratio_bp(eff_amt, ev.eff_stack_at_decision)
                            .unwrap_or(0)
                            .clamp(i32::MIN as i64, i32::MAX as i64) as i32
                    } else {
                        0
                    };
                    (
                        sz_pot,
                        sz_init,
                        sz_prev,
                        to_bb_x100(amt_for_bb),
                        to_bb_x100(ev.own_stack_before),
                        to_bb_x100(ev.eff_stack_at_decision + seat_street_bet[s]),
                        bet_to_eff,
                    )
                } else {
                    (0, 0.0f32, 0, 0, 0, 0, 0)
                };
            let tok = LineToken {
                actor_seat: seat,
                street: st_u8,
                action: act as u8,
                seat_nth: seat_nth[s],
                flags: tflags,
                size_to_pot_bp: sz_bp,
                size_to_init_pot_f32: sz_init_bp,
                size_to_prev_bp: sz_prev_bp,
                amount_bb_x100: amt_bb_x100,
                own_stack_bb_x100: own_st_x100,
                eff_stack_bb_x100: eff_st_x100,
                bet_to_eff_bp: bet_eff_bp,
            };
            if want_st_tok {
                scratch.street_tokens[st_i].push(tok);
                if (tflags & TOK_IS_FOLD) == 0 {
                    street_nonfold_cnt[st_i] = street_nonfold_cnt[st_i].saturating_add(1);
                }
            }
            if want_all_tok {
                scratch.all_tokens.push(tok);
            }
        }
        if act != ActionKind::Fold {
            street_has_nonfold = true;
            last_nonfold_ev_idx = ev_idx.min(u16::MAX as usize) as u16;
        }

        seat_stack[s] = (ev.own_stack_before - ev.amount).max(0);
        seat_street_bet[s] = ev.total_street_bet;
        if is_strict_ai || seat_stack[s] == 0 {
            allin[s] = true;
        }

        match act {
            ActionKind::Fold => {
                folded[s] = true;
                if sink.on_fold_action(
                    scratch,
                    seat,
                    st_u8,
                    opts.need_after_hero_fold,
                    &seat_nth,
                    last_nonfold_ev_idx,
                    &seat_initial_known,
                    &seat_initial_stack,
                    n_players,
                ) {
                    stopped_early = true;
                    seat_nth[s] = seat_nth[s].saturating_add(1);
                    break;
                }
            }
            ActionKind::Check => {
                n_checked = n_checked.saturating_add(1);
                if seat_nth[s] == 0 {
                    seat_prev_flags[s] |= PREV_HAS_CHECK | PREV_ONLY_CHECK;
                } else {
                    seat_prev_flags[s] |= PREV_HAS_CHECK;
                    seat_prev_flags[s] &= !PREV_ONLY_CHECK;
                }
            }
            ActionKind::Call => {
                running_pot = ev.pot_before + ev.amount;
                n_callers = n_callers.saturating_add(1);
                if st_u8 == 0 {
                    vpiped[s] = true;
                    if scratch.pf_raises == 0 {
                        scratch.n_limpers_total = scratch.n_limpers_total.saturating_add(1);
                    }
                    sink.on_vpip_call(scratch, seat);
                }
                seat_prev_flags[s] |= PREV_HAS_CALL;
                seat_prev_flags[s] &= !PREV_ONLY_CHECK;
            }
            ActionKind::Bet | ActionKind::Raise => {
                running_pot = ev.pot_before + ev.amount;
                scratch.aggr_count_street[st_i] = scratch.aggr_count_street[st_i].saturating_add(1);
                if st_u8 == 0 {
                    vpiped[s] = true;
                }
                if act == ActionKind::Raise || st_u8 == 0 {
                    had_raise_on_street = true;
                }
                let this_aggr_eff = if ev.effective_amount > 0 {
                    ev.effective_amount
                } else {
                    ev.amount
                };
                if (!is_incomplete_ai || facing_aggr_bet_eff == 0)
                    && (ev.total_street_bet > cur_bet || act == ActionKind::Bet)
                {
                    let aggr_street_before = (ev.total_street_bet - ev.amount).max(0);
                    facing_aggr_prev_bet = cur_bet;
                    facing_aggr_total_bet = ev.total_street_bet;
                    facing_aggr_bet_eff = this_aggr_eff;
                    facing_aggr_pot_before = ev.pot_before;
                    facing_aggr_to_call = to_call;
                    facing_aggr_eff_new_bet = aggr_street_before + this_aggr_eff;
                    facing_aggr_is_raise = act == ActionKind::Raise;
                }
                if is_incomplete_ai {
                    if ev.total_street_bet > cur_bet {
                        cur_bet = ev.total_street_bet;
                        aggr_seat = seat;
                        aggr_eff_allin = aggr_eff_allin || is_eff_ai;
                        aggr_h2n_allin = aggr_h2n_allin || is_h2n_ai;
                    }
                    n_callers = n_callers.saturating_add(1);
                    n_short = n_short.saturating_add(1);
                    short_last = true;
                    if cur_bet - full_level >= last_full_inc {
                        full_level = cur_bet;
                    }
                    if st_u8 == 0 {
                        if scratch.pf_raises == 0 {
                            scratch.n_limpers_total = scratch.n_limpers_total.saturating_add(1);
                        }
                        sink.on_vpip_pfr_aggr(scratch, seat);
                    }
                } else {
                    if raise_inc > last_full_inc {
                        last_full_inc = raise_inc;
                    }
                    if ev.total_street_bet > cur_bet {
                        cur_bet = ev.total_street_bet;
                    }
                    full_level = cur_bet;
                    n_bets = n_bets.saturating_add(1);
                    n_callers = 0;
                    aggr_seat = seat;
                    full_aggr_seat = seat;
                    aggr_eff_allin = is_eff_ai;
                    aggr_h2n_allin = is_h2n_ai;
                    if act == ActionKind::Bet {
                        aggr_bet_eff = this_aggr_eff;
                        aggr_pot_before = ev.pot_before;
                    } else {
                        aggr_bet_eff = 0;
                        aggr_pot_before = 0;
                    }
                    short_last = false;
                    if scratch.first_bettor[st_i] == 0xFF {
                        scratch.first_bettor[st_i] = seat;
                    }
                    if st_u8 == 0 {
                        scratch.pf_raises = scratch.pf_raises.saturating_add(1);
                        seat_raise_level[s] = scratch.pf_raises;
                        scratch.pfa_seat = seat;
                        if scratch.opener_seat == 0xFF {
                            scratch.opener_seat = seat;
                            scratch.open_to_units = ev.total_street_bet;
                            scratch.open_first_in =
                                Some(scratch.n_limpers_total == 0 && n_checked == 0);
                        }
                        sink.on_vpip_pfr_aggr(scratch, seat);
                    }
                }
                seat_prev_flags[s] |= if act == ActionKind::Bet {
                    PREV_HAS_BET
                } else {
                    PREV_HAS_RAISE
                };
                seat_prev_flags[s] &= !PREV_ONLY_CHECK;
            }
            _ => {}
        }

        seat_nth[s] = seat_nth[s].saturating_add(1);
        seat_acted_street[s] = true;
        seat_acted_bet[s] = cur_bet;
    }
    scratch.nb_street[cur_street as usize] = n_bets;
    if !street_finalized && cur_street < 4 {
        sink.finalize_street(scratch, &seat_nth, last_nonfold_ev_idx);
        if opts.line_mask != 0 {
            finalize_street_tokens(
                &mut scratch.street_tokens[cur_street as usize],
                &mut scratch.all_tokens,
                all_tok_street_start,
                &seat_nth,
            );
        }
    }
    if !stopped_early {
        let mut live_cnt = 0u8;
        let mut act_cnt = 0u8;
        for s in 0..n_players {
            if !folded[s] {
                live_cnt += 1;
                if !allin[s] {
                    act_cnt += 1;
                }
            }
        }
        for st_i in 1..=3usize {
            if hand.board_lens[0] >= (st_i as u8) + 2 && !street_started[st_i] {
                scratch.n_street_start[st_i] = live_cnt;
                scratch.n_active_start[st_i] = act_cnt;
                scratch.street_initial_pot[st_i] = running_pot;
            }
        }
    }
    sink.finish(
        scratch,
        hand,
        opts,
        stopped_early,
        &street_started,
        &seat_initial_known,
        &seat_initial_stack,
        n_players,
    );
}

/// Infer seat positions for non-hero seats from `sb_seat` / `bb_seat` / `hero_pos` and `n_players`.
fn infer_seat_positions(
    n: usize,
    sb_seat: u8,
    bb_seat: u8,
    hero_seat: u8,
    hero_pos: u8,
    dead_sb: bool,
    out: &mut [u8; 16],
) {
    if n < 2 || n > 16 {
        return;
    }
    if n == 2 {
        if (hero_seat as usize) < n {
            out[hero_seat as usize] = hero_pos;
            let other = 1 - (hero_seat as usize);
            out[other] = if hero_pos == Position::Bb as u8 {
                Position::Sb as u8
            } else {
                Position::Bb as u8
            };
        }
        return;
    }
    const FROM_BTN: [Position; 8] = [
        Position::Btn,
        Position::Co,
        Position::Hj,
        Position::Lj,
        Position::Utg2,
        Position::Utg1,
        Position::Utg,
        Position::Ep,
    ];
    if (bb_seat as usize) < n {
        let bb = bb_seat as usize;
        out[bb] = Position::Bb as u8;
        let expected_2slot = |s: usize| -> u8 {
            let k = (bb + n - 1 - s) % n;
            FROM_BTN[k.min(FROM_BTN.len() - 1)] as u8
        };
        let expected_3slot = |s: usize, sb: usize| -> u8 {
            if s == sb {
                Position::Sb as u8
            } else {
                let k = (sb + n - 1 - s) % n;
                FROM_BTN[k.min(FROM_BTN.len() - 1)] as u8
            }
        };
        let has_explicit_sb = (sb_seat as usize) < n && sb_seat != bb_seat;
        let candidate_sb = if has_explicit_sb {
            sb_seat as usize
        } else {
            (bb + n - 1) % n
        };
        let legacy_two_slot = !dead_sb
            && (hero_seat as usize) < n
            && hero_pos != 0
            && hero_seat != bb_seat
            && {
                let hs = hero_seat as usize;
                hero_pos != expected_3slot(hs, candidate_sb) && hero_pos == expected_2slot(hs)
            };
        if dead_sb || legacy_two_slot {
            for k in 0..n.saturating_sub(1) {
                let s = (bb + n - 1 - k) % n;
                if s == bb {
                    continue;
                }
                out[s] = FROM_BTN[k.min(FROM_BTN.len() - 1)] as u8;
            }
        } else {
            let sb = candidate_sb;
            out[sb] = Position::Sb as u8;
            for k in 0..n.saturating_sub(2) {
                let s = (sb + n - 1 - k) % n;
                if s == bb || s == sb {
                    continue;
                }
                out[s] = FROM_BTN[k.min(FROM_BTN.len() - 1)] as u8;
            }
        }
    } else if (sb_seat as usize) < n {
        // E.g. 888 `posts big blind [0]` (BB all-in on ante -> no PostBb event): derive BB from SB.
        let sb = sb_seat as usize;
        let bb = (sb + 1) % n;
        out[bb] = Position::Bb as u8;
        if dead_sb {
            // In two-slot dead-SB (`SB on BTN`), SB seat is also BTN.
            out[sb] = Position::Btn as u8;
            for k in 1..n.saturating_sub(1) {
                let s = (sb + n - k) % n;
                if s == bb || s == sb {
                    continue;
                }
                out[s] = FROM_BTN[k.min(FROM_BTN.len() - 1)] as u8;
            }
        } else {
            out[sb] = Position::Sb as u8;
            for k in 0..n.saturating_sub(2) {
                let s = (sb + n - 1 - k) % n;
                if s == bb || s == sb {
                    continue;
                }
                out[s] = FROM_BTN[k.min(FROM_BTN.len() - 1)] as u8;
            }
        }
    } else if (hero_seat as usize) < n && hero_pos != 0 {
        // Both SB and BB posted 0 chips: reconstruct full clockwise ring from Hero's canonical position.
        let mut ring_pos: Vec<u8> = Vec::with_capacity(n);
        if dead_sb {
            ring_pos.push(Position::Btn as u8);
            ring_pos.push(Position::Bb as u8);
            let m = n.saturating_sub(2);
            for k in (1..=m).rev() {
                ring_pos.push(FROM_BTN[k.min(FROM_BTN.len() - 1)] as u8);
            }
        } else {
            ring_pos.push(Position::Btn as u8);
            ring_pos.push(Position::Sb as u8);
            ring_pos.push(Position::Bb as u8);
            let m = n.saturating_sub(3);
            for k in (1..=m).rev() {
                ring_pos.push(FROM_BTN[k.min(FROM_BTN.len() - 1)] as u8);
            }
        }
        if let Some(hero_ring_idx) = ring_pos.iter().position(|&p| p == hero_pos) {
            let hs = hero_seat as usize;
            for (j, &pos_val) in ring_pos.iter().enumerate() {
                let s = (hs + n + j - hero_ring_idx) % n;
                out[s] = pos_val;
            }
        }
    }
    if (hero_seat as usize) < 16 && hero_pos != 0 {
        out[hero_seat as usize] = hero_pos;
    }
}

/// Evaluate global/query `decision_stack_filters` (`EffStackAtDecision`, `OwnStack`, `EffStackVpiped`,
/// `PairwisePostflop`, `StartingEffStack`) for a single player hand cleanly with full parity to [`HandScratch`].
pub fn hand_matches_decision_stacks(
    hand: &HandRec,
    player: &PlayerHandRec,
    events: &[EventV2Rec],
    filter: &CompiledFilter,
) -> bool {
    if filter.decision_stack_filters.is_empty() || hand.bb_units <= 0 {
        return true;
    }
    // Use the same division as QueryFilter. Multiplication by a rounded
    // reciprocal can move an exact stack to either side of a bucket boundary.
    let bb = hand.bb_units as f64;
    let start_own_bb = player.starting_stack as f64 / bb;
    let need_start_eff = filter.needs_starting_eff_stack();
    if filter
        .decision_stack_filters
        .iter()
        .any(|sf| sf.basis == StackBasis::PairwisePostflop)
    {
        let mut scratch = HandScratch::new();
        scratch.replay_with_opts(
            hand,
            player,
            events,
            ReplayOpts {
                line_mask: 0,
                need_seat_positions: false,
                need_after_hero_fold: need_start_eff,
                max_street: 3,
            },
        );
        return filter.matches_decision_stacks(
            scratch.first_dec_own_stack as f64 / bb,
            scratch.first_dec_eff_stack as f64 / bb,
            scratch.first_dec_eff_vpip as f64 / bb,
            scratch.first_dec_pairwise as f64 / bb,
            start_own_bb,
            scratch.starting_eff_stack as f64 / bb,
        );
    }

    let hero_seat = player.seat_idx;
    let saw_flop = (player.preflop_flags & pf_flags::SAW_FLOP) != 0;
    let n_players = (hand.n_players as usize).min(16);

    let mut cur_street: u8 = 0;
    let mut hero_allin = false;
    let mut first_dec_recorded = false;
    let mut first_own: Units = player.starting_stack;
    let mut first_eff: Units = player.starting_stack;
    let mut first_vpip: Units = player.starting_stack;
    let mut seat_initial_known = [false; 16];
    let mut seat_initial_stack = [0i64; 16];

    for ev in events {
        let st_u8 = ev.street;
        if st_u8 == Street::Meta as u8 {
            continue;
        }
        let invalid_legacy_street = st_u8 < 4
            && (st_u8 < cur_street || (st_u8 > 0 && hand.board_lens[0] < st_u8 + 2));
        if st_u8 >= 4 || invalid_legacy_street {
            break;
        }
        cur_street = st_u8;
        let act = ActionKind::from_u8(ev.action);
        let seat = ev.actor_seat;
        if seat >= 16 {
            continue;
        }
        let s = seat as usize;
        if need_start_eff && !seat_initial_known[s] {
            seat_initial_stack[s] = ev.own_stack_before + ev.actor_invested_before;
            seat_initial_known[s] = true;
        }
        if act.is_post() {
            if seat == hero_seat
                && ((ev.flags & ev_flags::STRICT_ALLIN) != 0
                    || (ev.own_stack_before - ev.amount).max(0) == 0)
            {
                hero_allin = true;
            }
            continue;
        }
        if act == ActionKind::UncalledReturn || !act.is_decision() {
            continue;
        }
        if act == ActionKind::Fold
            && (ev.flags & ev_flags::SYNTHESIZED_FOLD) != 0
            && ((seat == hero_seat && hero_allin) || ev.own_stack_before == 0)
        {
            continue;
        }
        if seat == hero_seat && (st_u8 == 0 || saw_flop) && !first_dec_recorded {
            first_dec_recorded = true;
            first_own = ev.own_stack_before;
            first_eff = ev.eff_stack_at_decision;
            first_vpip = ev.eff_stack_vpiped;
            if !need_start_eff {
                break;
            }
        }
        if seat == hero_seat
            && ((ev.flags & ev_flags::STRICT_ALLIN) != 0
                || (ev.own_stack_before - ev.amount).max(0) == 0)
        {
            hero_allin = true;
        }
    }

    let starting_eff_stack = if need_start_eff {
        let mut max_other_initial: Units = 0;
        let mut any_other_initial = false;
        for j in 0..n_players {
            if j != hero_seat as usize && seat_initial_known[j] {
                if !any_other_initial || seat_initial_stack[j] > max_other_initial {
                    max_other_initial = seat_initial_stack[j];
                    any_other_initial = true;
                }
            }
        }
        if any_other_initial {
            player.starting_stack.min(max_other_initial)
        } else {
            player.starting_stack.min(first_eff)
        }
    } else {
        first_eff
    };

    filter.matches_decision_stacks(
        first_own as f64 / bb,
        first_eff as f64 / bb,
        first_vpip as f64 / bb,
        first_eff as f64 / bb,
        start_own_bb,
        starting_eff_stack as f64 / bb,
    )
}

/// Read-only view passed to `CompiledPred::eval` and numeric field readers.
pub(crate) struct EvalView<'a> {
    pub hand: &'a HandRec,
    pub player: &'a PlayerHandRec,
    pub scratch: &'a HandScratch,
    pub dec: Option<&'a DecisionCtx>,
    pub allin_mode: AllInMode,
}

impl<'a> EvalView<'a> {
    #[inline]
    pub fn bb_f64(&self) -> f64 {
        self.hand.bb_units.max(1) as f64
    }

    #[inline]
    pub fn current_hand_class_raw(&self) -> Option<u8> {
        let st = self.dec.map(|d| d.street).unwrap_or(Street::River);
        let raw = match st {
            Street::Flop => self.player.flop_hand_class,
            Street::Turn => self.player.turn_hand_class,
            Street::River => self.player.river_hand_class,
            _ => 0,
        };
        if raw != 0 {
            return Some(raw);
        }
        // Fallback: classify on the fly if hole cards and primary board are available
        let hl = (self.player.hole_len as usize).min(6);
        let need_hole = GameType::from_u8(self.hand.game_type).hole_card_count() as usize;
        if hl >= need_hole && matches!(st, Street::Flop | Street::Turn | Street::River) {
            let need_board = match st {
                Street::Flop => 3usize,
                Street::Turn => 4usize,
                Street::River => 5usize,
                _ => return None,
            };
            if (self.hand.board_lens[0] as usize) >= need_board {
                let mut hole = [Card::NONE; 6];
                for i in 0..hl {
                    hole[i] = Card(self.player.hole_cards[i]);
                }
                let mut board = [Card::NONE; 5];
                for i in 0..need_board {
                    board[i] = Card(self.hand.boards[i]);
                }
                return classify_hand(&hole[..hl], &board[..need_board]).map(|f| f.packed);
            }
        }
        None
    }

    #[inline]
    pub fn current_postflop_category(&self) -> Option<pd_equity::classify::PostflopCategory> {
        self.current_hand_class_raw()
            .and_then(unpack_postflop_category)
    }

    #[inline]
    pub fn read_field(&self, field: NumericField) -> f64 {
        let bb = self.bb_f64();
        match field {
            NumericField::OneBb => 1.0,
            NumericField::BbUnits => self.hand.bb_units as f64 / UNIT_SCALE as f64,
            NumericField::SbBb => self.hand.sb_units as f64 / bb,
            NumericField::AnteBb => self.hand.ante_units as f64 / bb,
            NumericField::StraddleBb => self.hand.straddle_units as f64 / bb,
            NumericField::StartingStackBb => self.player.starting_stack as f64 / bb,
            NumericField::StartingEffStackBb => self.scratch.starting_eff_stack as f64 / bb,
            NumericField::OwnStackBb => self
                .dec
                .map_or(self.player.starting_stack, |d| d.own_stack_before)
                as f64
                / bb,
            NumericField::EffStackAtDecisionBb => self
                .dec
                .map_or(self.scratch.first_dec_eff_stack, |d| d.eff_stack_at_decision)
                as f64
                / bb,
            NumericField::EffStackVpipedBb => self
                .dec
                .map_or(self.scratch.first_dec_eff_vpip, |d| d.eff_stack_vpiped)
                as f64
                / bb,
            NumericField::PairwiseEffStackBb => self
                .dec
                .map_or(self.scratch.first_dec_pairwise, |d| d.pairwise_eff_stack)
                as f64
                / bb,
            NumericField::OwnTotalStreetStackBb => self
                .dec
                .map_or(self.player.starting_stack, |d| d.own_total_street)
                as f64
                / bb,
            NumericField::EffTotalStreetStackBb => self
                .dec
                .map_or(self.scratch.first_dec_eff_stack, |d| d.eff_total_street)
                as f64
                / bb,
            NumericField::EffTotalStreetVpipedBb => self
                .dec
                .map_or(self.scratch.first_dec_eff_vpip, |d| d.eff_total_street_vpiped)
                as f64
                / bb,
            NumericField::RemainingAfterActionBb => {
                self.dec.map_or(0, |d| d.remaining_after) as f64 / bb
            }
            NumericField::PotBeforeBb => self.dec.map_or(0, |d| d.pot_before) as f64 / bb,
            NumericField::StreetInitialPotBb => {
                self.dec.map_or(0, |d| d.street_initial_pot) as f64 / bb
            }
            NumericField::FlopInitialPotBb => self.scratch.street_initial_pot[1] as f64 / bb,
            NumericField::TurnInitialPotBb => self.scratch.street_initial_pot[2] as f64 / bb,
            NumericField::RiverInitialPotBb => self.scratch.street_initial_pot[3] as f64 / bb,
            NumericField::ToCallBb => self.dec.map_or(0, |d| d.to_call) as f64 / bb,
            NumericField::CallAmountBb => self
                .dec
                .map_or(0, |d| d.to_call.min(d.own_stack_before))
                as f64
                / bb,
            NumericField::CallSizeToPotBp => self.dec.map_or(0.0, |d| {
                if d.pot_before > 0 {
                    (d.to_call.min(d.own_stack_before) as f64) * 10_000.0 / (d.pot_before as f64)
                } else {
                    0.0
                }
            }),
            NumericField::CallSizeToInitialPotBp => self.dec.map_or(0.0, |d| {
                let denom = if d.street_initial_pot > 0 {
                    d.street_initial_pot
                } else if d.street == Street::Preflop {
                    d.pot_before
                } else {
                    0
                };
                if denom > 0 {
                    (d.to_call.min(d.own_stack_before) as f64) * 10_000.0 / (denom as f64)
                } else {
                    0.0
                }
            }),
            NumericField::AmountBb => self.dec.map_or(0, |d| d.amount) as f64 / bb,
            NumericField::EffectiveAmountBb => {
                self.dec.map_or(0, |d| d.effective_amount) as f64 / bb
            }
            NumericField::TotalStreetBetBb => {
                self.dec.map_or(0, |d| d.total_street_bet) as f64 / bb
            }
            NumericField::EffectiveTotalStreetBetBb => {
                self.dec.map_or(0, |d| d.effective_total_street_bet) as f64 / bb
            }
            NumericField::PrevBetIncrementBb => {
                self.dec.map_or(0, |d| d.prev_bet_increment) as f64 / bb
            }
            NumericField::OpenToBb => self.scratch.open_to_units as f64 / bb,
            NumericField::MinRaiseToBb => {
                self.dec
                    .map_or(0, |d| d.facing_bet_before + d.prev_bet_increment.max(self.hand.bb_units))
                    as f64
                    / bb
            }
            NumericField::MinRaiseAddBb => {
                self.dec
                    .map_or(0, |d| d.to_call + d.prev_bet_increment.max(self.hand.bb_units)) as f64
                    / bb
            }
            NumericField::Spr => self.dec.map_or(0.0, |d| {
                if d.pot_before > 0 {
                    d.eff_stack_at_decision as f64 / d.pot_before as f64
                } else {
                    0.0
                }
            }),
            NumericField::StreetInitialSpr => self.dec.map_or(0.0, |d| {
                if d.street_initial_pot > 0 {
                    d.eff_stack_at_decision as f64 / d.street_initial_pot as f64
                } else {
                    0.0
                }
            }),
            NumericField::SizeToPotBp => self.dec.map_or(0.0, |d| {
                if d.pot_before > 0 {
                    let num = if d.effective_amount > 0 {
                        d.effective_amount
                    } else {
                        d.amount
                    };
                    (num as f64) * 10_000.0 / (d.pot_before as f64)
                } else if !d.size_to_pot_bp_cached.is_nan() {
                    d.size_to_pot_bp_cached
                } else {
                    0.0
                }
            }),
            NumericField::SizeToPotPct => {
                self.dec.and_then(|d| d.size_to_pot_bp()).unwrap_or(0) as f64 / 100.0
            }
            NumericField::SizeToInitialPotBp => self.dec.map_or(0.0, |d| {
                let num = if d.effective_amount > 0 {
                    d.effective_amount
                } else {
                    d.amount
                };
                let denom = if d.street_initial_pot > 0 {
                    d.street_initial_pot
                } else if d.street == Street::Preflop {
                    d.pot_before
                } else {
                    0
                };
                if denom > 0 {
                    (num as f64) * 10_000.0 / (denom as f64)
                } else {
                    0.0
                }
            }),
            NumericField::SizeToPrevActionBp => self
                .dec
                .and_then(|d| d.size_to_prev_action_bp(self.hand.bb_units))
                .unwrap_or(0) as f64,
            NumericField::SizePlPotPctBp => {
                self.dec.and_then(|d| d.size_pl_pot_pct_bp()).unwrap_or(0) as f64
            }
            NumericField::RaiseMultipleX => {
                self.dec
                    .and_then(|d| d.size_to_prev_action_bp(self.hand.bb_units))
                    .unwrap_or(0) as f64
                    / 10_000.0
            }
            NumericField::AggrSizeToPotBp => self
                .dec
                .and_then(|d| ratio_bp(d.aggr_bet_eff, d.aggr_pot_before))
                .unwrap_or(0) as f64,
            NumericField::FacingBetBb => self.dec.map_or(0, |d| d.facing_bet_before) as f64 / bb,
            NumericField::HeroInvestedBeforeBb => {
                self.dec.map_or(0, |d| d.actor_net_invested_before) as f64 / bb
            }
            NumericField::NetBb => self.player.net_units as f64 / bb,
            NumericField::EvNetBb => self.player.ev_net_units as f64 / bb,
            NumericField::EvFromNodeBb => self
                .dec
                .map_or(self.player.ev_net_units, |d| d.ev_from_node_units)
                as f64
                / bb,
            NumericField::NetCurrency => self.player.net_units as f64 / UNIT_SCALE as f64,
            NumericField::EvNetCurrency => self.player.ev_net_units as f64 / UNIT_SCALE as f64,
            NumericField::ActionNumOnStreet => self.dec.map_or(0, |d| d.nth) as f64,
            NumericField::NBets => self.dec.map_or(0, |d| d.n_bets) as f64,
            NumericField::NCallers => self.dec.map_or(0, |d| d.n_callers) as f64,
            NumericField::NChecked => self.dec.map_or(0, |d| d.n_checked) as f64,
            NumericField::NShortAllins => self.dec.map_or(0, |d| d.n_short) as f64,
            NumericField::NLimpers => self
                .dec
                .map_or(self.scratch.n_limpers_total, |d| d.n_limpers)
                as f64,
            NumericField::PreflopRaises => self.scratch.pf_raises as f64,
            NumericField::HeroPreflopRaiseLevel => {
                self.dec.map_or(0, |d| d.hero_pf_raise_level) as f64
            }
            NumericField::NPlayers => self.hand.n_players as f64,
            NumericField::TableMax => self.hand.table_max as f64,
            NumericField::NStreet => self.dec.map_or(self.hand.n_players, |d| d.n_street) as f64,
            NumericField::NStreetActive => self
                .dec
                .map_or(self.scratch.n_active_start[0], |d| d.n_street_active)
                as f64,
            NumericField::NActiveWithChips => self
                .dec
                .map_or(self.scratch.n_active_start[0], |d| d.n_active_with_chips)
                as f64,
            NumericField::NLeft => self.dec.map_or(self.hand.n_players, |d| d.n_left) as f64,
            NumericField::NFlop => self.scratch.n_street_start[1] as f64,
            NumericField::NFlopActive => self.scratch.n_active_start[1] as f64,
            NumericField::NTurn => self.scratch.n_street_start[2] as f64,
            NumericField::NTurnActive => self.scratch.n_active_start[2] as f64,
            NumericField::NRiver => self.scratch.n_street_start[3] as f64,
            NumericField::NRiverActive => self.scratch.n_active_start[3] as f64,
            NumericField::NbFlop => self.scratch.nb_street[1] as f64,
            NumericField::NbTurn => self.scratch.nb_street[2] as f64,
            NumericField::NbRiver => self.scratch.nb_street[3] as f64,
            NumericField::StreetIdx => self.dec.map_or(0, |d| d.street as u8) as f64,
            NumericField::TimeMs => self.dec.map_or(0, |d| d.time_ms) as f64,
            NumericField::HandClassCode => self
                .current_hand_class_raw()
                .and_then(unpack_hand_class)
                .map_or(-1.0, |c| c as u8 as f64),
            NumericField::PostflopCategoryCode => self
                .current_postflop_category()
                .map_or(-1.0, |c| c as u8 as f64),
            NumericField::Combo169 => {
                if self.player.hole_len == 2 {
                    Card::matrix_169_index(
                        Card(self.player.hole_cards[0]),
                        Card(self.player.hole_cards[1]),
                    )
                    .map_or(-1.0, |idx| idx as f64)
                } else {
                    -1.0
                }
            }
            NumericField::BuyinCents => {
                if self.hand.buyin_is_known() {
                    self.hand.buyin_usd_cents() as f64
                } else {
                    -1.0
                }
            }
            NumericField::BountyUnits => self.player.bounty_units as f64 / UNIT_SCALE as f64,
            NumericField::FacingSizeToPotBp => self
                .dec
                .and_then(|d| d.facing_size_to_pot_bp())
                .unwrap_or(0) as f64,
            NumericField::FacingSizeToInitialPotBp => self
                .dec
                .map_or(0.0, |d| {
                    let denom = if d.street_initial_pot > 0 {
                        d.street_initial_pot
                    } else if d.street == Street::Preflop {
                        d.facing_aggr_pot_before
                    } else {
                        0
                    };
                    if d.facing_aggr_bet_eff > 0 && denom > 0 {
                        (d.facing_aggr_bet_eff as f64) * 10_000.0 / (denom as f64)
                    } else {
                        0.0
                    }
                }),
            NumericField::FacingSizeToPrevActionBp => self
                .dec
                .and_then(|d| d.facing_size_to_prev_action_bp(self.hand.bb_units))
                .unwrap_or(0) as f64,
            NumericField::FacingEffectiveBetBb => self
                .dec
                .map_or(0, |d| {
                    if d.facing_aggr_is_raise && d.facing_aggr_eff_new_bet > 0 {
                        d.facing_aggr_eff_new_bet
                    } else if d.facing_aggr_bet_eff > 0 {
                        d.facing_aggr_bet_eff
                    } else {
                        d.facing_bet_before
                    }
                }) as f64
                / bb,
        }
    }
}

// ============================================================================
// Stat Registry (Case-Insensitive Lookup for Plain + Expression Stats)
// ============================================================================

#[derive(Clone, Debug)]
pub enum StatDef {
    Plain(PlainStatDef),
    Expression(ExpressionStatDef),
}

impl StatDef {
    pub fn id(&self) -> &str {
        match self {
            Self::Plain(p) => &p.id,
            Self::Expression(e) => &e.id,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct StatRegistry {
    defs: Vec<StatDef>,
    by_lower: HashMap<String, usize>,
}

impl StatRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_plain(&mut self, def: PlainStatDef) {
        let key = def.id.to_ascii_lowercase();
        if let Some(&idx) = self.by_lower.get(&key) {
            self.defs[idx] = StatDef::Plain(def);
        } else {
            let idx = self.defs.len();
            self.by_lower.insert(key, idx);
            self.defs.push(StatDef::Plain(def));
        }
    }

    pub fn register_expression(&mut self, def: ExpressionStatDef) {
        let key = def.id.to_ascii_lowercase();
        if let Some(&idx) = self.by_lower.get(&key) {
            self.defs[idx] = StatDef::Expression(def);
        } else {
            let idx = self.defs.len();
            self.by_lower.insert(key, idx);
            self.defs.push(StatDef::Expression(def));
        }
    }

    pub fn merge_from(&mut self, other: &StatRegistry) {
        for d in &other.defs {
            match d {
                StatDef::Plain(p) => self.register_plain(p.clone()),
                StatDef::Expression(e) => self.register_expression(e.clone()),
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&StatDef> {
        self.by_lower
            .get(&id.to_ascii_lowercase())
            .map(|&idx| &self.defs[idx])
    }

    pub fn get_plain(&self, id: &str) -> Option<&PlainStatDef> {
        match self.get(id)? {
            StatDef::Plain(p) => Some(p),
            StatDef::Expression(_) => None,
        }
    }

    pub fn get_expression(&self, id: &str) -> Option<&ExpressionStatDef> {
        match self.get(id)? {
            StatDef::Expression(e) => Some(e),
            StatDef::Plain(_) => None,
        }
    }

    pub fn len(&self) -> usize {
        self.defs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    pub fn all_ids(&self) -> Vec<&str> {
        self.defs.iter().map(|d| d.id()).collect()
    }

    pub fn plain_defs(&self) -> impl Iterator<Item = &PlainStatDef> {
        self.defs.iter().filter_map(|d| match d {
            StatDef::Plain(p) => Some(p),
            _ => None,
        })
    }

    /// Recursively resolve all plain stat dependencies of `stat_id` (handles Expression -> Expression -> Plain).
    pub fn resolve_plain_dependencies(&self, stat_id: &str) -> Result<Vec<String>> {
        let mut plain_out = Vec::new();
        let mut visiting = HashSet::new();
        let mut visited = HashSet::new();
        self.collect_deps(stat_id, &mut visiting, &mut visited, &mut plain_out)?;
        Ok(plain_out)
    }

    fn collect_deps(
        &self,
        id: &str,
        visiting: &mut HashSet<String>,
        visited: &mut HashSet<String>,
        plain_out: &mut Vec<String>,
    ) -> Result<()> {
        let key = id.to_ascii_lowercase();
        if visiting.contains(&key) {
            return Err(StatsError::CyclicExpression(id.to_string()));
        }
        if visited.contains(&key) {
            return Ok(());
        }
        let def = self
            .get(id)
            .ok_or_else(|| StatsError::UnknownStat(id.to_string()))?;
        match def {
            StatDef::Plain(p) => {
                visited.insert(key);
                plain_out.push(p.id.clone());
            }
            StatDef::Expression(e) => {
                visiting.insert(key.clone());
                for dep in e.referenced_stat_ids()? {
                    self.collect_deps(&dep, visiting, visited, plain_out)?;
                }
                visiting.remove(&key);
                visited.insert(key);
            }
        }
        Ok(())
    }
}

// ============================================================================
// Compiled Batch Plan & Parallel Bytecode Stat Engine (with QuickGuard fast path)
// ============================================================================

const DTAG_NBETS_0: u128 = 1 << 0;
const DTAG_NBETS_1: u128 = 1 << 1;
const DTAG_NBETS_2: u128 = 1 << 2;
const DTAG_NBETS_3: u128 = 1 << 3;
const DTAG_NBETS_GE1: u128 = 1 << 4;
const DTAG_NBETS_GE2: u128 = 1 << 5;
const DTAG_UNOPENED: u128 = 1 << 6;
pub(crate) const DTAG_IS_PFA: u128 = 1 << 7;
const DTAG_NOT_PFA: u128 = 1 << 8;
const DTAG_RAISE_AVAIL: u128 = 1 << 9;
const DTAG_NAI_RAISE_AVAIL: u128 = 1 << 10;
const DTAG_NTH_0: u128 = 1 << 11;
const DTAG_NTH_1: u128 = 1 << 12;
const DTAG_NCALLERS_0: u128 = 1 << 13;
const DTAG_NCALLERS_GE1: u128 = 1 << 14;
const DTAG_NCHECKED_GE1: u128 = 1 << 15;
const DTAG_AGGR_IS_PFA: u128 = 1 << 16;
const DTAG_PREV_ONLY_CHECK: u128 = 1 << 17;
const DTAG_PREV_EMPTY_OR_CHECK: u128 = 1 << 18;
const DTAG_PREV_HAS_BET_RAISE: u128 = 1 << 19;
const DTAG_IS_IP_ALL: u128 = 1 << 20;
const DTAG_IS_OOP_ALL: u128 = 1 << 21;
const DTAG_PFA_IN: u128 = 1 << 22;
const DTAG_NOT_PFA_ALLIN: u128 = 1 << 23;
const DTAG_PFA_BEFORE: u128 = 1 << 24;
const DTAG_NOT_PFA_BEFORE: u128 = 1 << 25;
const DTAG_OPEN_FIRST_IN: u128 = 1 << 26;
const DTAG_NO_RAISE_BEFORE: u128 = 1 << 27;
const DTAG_PF_RLEV_1: u128 = 1 << 28;
const DTAG_PF_RLEV_2: u128 = 1 << 29;
const DTAG_NOT_BB: u128 = 1 << 30;
const DTAG_NOT_LIMP_POT: u128 = 1 << 31;

const DTAG_POT_UNOPENED: u128 = 1 << 32;
const DTAG_POT_LIMP: u128 = 1 << 33;
const DTAG_POT_SRP: u128 = 1 << 34;
const DTAG_POT_3BP: u128 = 1 << 35;
const DTAG_POT_4BP: u128 = 1 << 36;
const DTAG_NFLOP_2: u128 = 1 << 37;
const DTAG_NFLOP_MW: u128 = 1 << 38;
const DTAG_IS_CASH: u128 = 1 << 39;
const DTAG_IS_TOURN: u128 = 1 << 40;
const DTAG_IS_PKO: u128 = 1 << 41;
pub(crate) const DTAG_SAW_FLOP: u128 = 1 << 42;
pub(crate) const DTAG_SAW_TURN: u128 = 1 << 43;
pub(crate) const DTAG_SAW_RIVER: u128 = 1 << 44;
const DTAG_FACING_BET: u128 = 1 << 45;
const DTAG_NOT_FACING_BET: u128 = 1 << 46;
pub(crate) const DTAG_HERO_VPIP: u128 = 1 << 47;
pub(crate) const DTAG_HERO_PFR: u128 = 1 << 48;
const DTAG_NOT_WALK: u128 = 1 << 49;
const DTAG_NCHECKED_0: u128 = 1 << 50;
pub(crate) const DTAG_FACING_ALLIN: u128 = 1 << 51;
pub(crate) const DTAG_NOT_FACING_ALLIN: u128 = 1 << 52;
const DTAG_HAS_RAISE_BEFORE: u128 = 1 << 53;
const DTAG_NSTREET_2: u128 = 1 << 54;
const DTAG_NSTREET_MW: u128 = 1 << 55;
const DTAG_NTH_GE1: u128 = 1 << 56;
const DTAG_PF_AGGR_GE1: u128 = 1 << 57;
const DTAG_PF_AGGR_GE2: u128 = 1 << 58;
const DTAG_NBFLOP_GE1: u128 = 1 << 59;
const DTAG_NBFLOP_GE2: u128 = 1 << 60;
const DTAG_NBTURN_GE1: u128 = 1 << 61;
const DTAG_NBTURN_GE2: u128 = 1 << 62;
const DTAG_IS_LAST_FOR_HERO: u128 = 1 << 63;
const DTAG_IS_LAST_NONFOLD: u128 = 1 << 64;
pub(crate) const DTAG_CALL_IS_ALLIN: u128 = 1 << 65;
pub(crate) const DTAG_NOT_CALL_IS_ALLIN: u128 = 1 << 66;
const DTAG_NSHORT_0: u128 = 1 << 67;
const DTAG_IS_IP_VPIPED: u128 = 1 << 68;
const DTAG_IS_OOP_VPIPED: u128 = 1 << 69;
const DTAG_FULL_RAISE_AVAIL: u128 = 1 << 70;
const DTAG_FACING_SHORT_ALLIN: u128 = 1 << 71;
const DTAG_HAD_RAISE_ON_STREET: u128 = 1 << 72;
const DTAG_IS_FIRST_RAISE_ON_STREET: u128 = 1 << 73;
const DTAG_PREV_HAS_CALL: u128 = 1 << 74;
const DTAG_PREV_NO_CALL: u128 = 1 << 75;
const DTAG_PREV_NON_EMPTY: u128 = 1 << 76;
const DTAG_PF_FOLD_OPP: u128 = 1 << 77;
pub(crate) const DTAG_IS_MODE_ALLIN: u128 = 1 << 78;
pub(crate) const DTAG_NOT_MODE_ALLIN: u128 = 1 << 79;

pub(crate) const HOT_EXACT_OPP: u8 = 1 << 0;
pub(crate) const HOT_EVERY: u8 = 1 << 1;
pub(crate) const HOT_HAS_FILTER: u8 = 1 << 2;
pub(crate) const HOT_IS_MEAN: u8 = 1 << 3;
pub(crate) const HOT_EXACT_ACT: u8 = 1 << 4;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FastMulCmp {
    pub(crate) lhs: NumericField,
    pub(crate) rhs: NumericField,
    pub(crate) factor_bits: u64,
    pub(crate) strict_gt: bool,
}

impl FastMulCmp {
    #[inline]
    pub(crate) fn matches(self, view: &EvalView<'_>) -> bool {
        let lv = view.read_field(self.lhs);
        let rv = view.read_field(self.rhs);
        if lv.is_nan() || rv.is_nan() {
            return false;
        }
        let rhs_scaled = f64::from_bits(self.factor_bits) * rv;
        if self.strict_gt {
            lv > rhs_scaled
        } else {
            lv >= rhs_scaled
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct HotDecisionSlot {
    pub(crate) req_dec_tags: u128,
    pub(crate) req_act_tags: u128,
    pub(crate) slot: usize,
    /// Optional deduplicated prior-street `LinePattern` ID (`u16::MAX` = none), evaluated at most ONCE per hand!
    pub(crate) req_line_id: u16,
    /// Optional deduplicated current-street `LinePattern` ID (`u16::MAX` = none), evaluated at most ONCE per decision!
    pub(crate) req_curr_line_id: u16,
    /// Sound `[min, max]` bounds on `dec.street_nonfold_tok_end` from same-street `LineMatch` in `opp`.
    pub(crate) min_nonfold_toks: u8,
    pub(crate) max_nonfold_toks: u8,
    #[allow(dead_code)]
    pub(crate) req_act_mask: u8,
    pub(crate) flags: u8,
    pub(crate) fast_cmp: Option<FastMulCmp>,
    pub(crate) act_band: Option<NumericBand>,
}

/// Necessary (and when `exact_opp`, sufficient) numeric interval shared by a group of stats.
/// Uses `v5.0.96` `field_priority` so selective stack/SPR/sizing ranges are never shadowed by
/// `NStreet`/`NFlop`, and skips exact-2 `NStreet`/`NFlop` already covered by `DTAG_NSTREET_2`/`DTAG_NFLOP_2`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct NumericBand {
    pub(crate) field: NumericField,
    pub(crate) divisor: Option<NumericField>,
    pub(crate) low_bits: u64,
    pub(crate) high_bits: u64,
}

impl NumericBand {
    fn field_priority(field: NumericField, has_divisor: bool) -> u8 {
        if has_divisor {
            return 2;
        }
        match field {
            NumericField::EffTotalStreetStackBb
            | NumericField::OwnTotalStreetStackBb
            | NumericField::EffTotalStreetVpipedBb
            | NumericField::OwnStackBb
            | NumericField::EffStackAtDecisionBb
            | NumericField::StartingEffStackBb
            | NumericField::EffStackVpipedBb
            | NumericField::PairwiseEffStackBb
            | NumericField::Spr
            | NumericField::StreetInitialSpr
            | NumericField::AggrSizeToPotBp
            | NumericField::CallSizeToPotBp
            | NumericField::SizeToPotBp
            | NumericField::SizeToPrevActionBp
            | NumericField::FacingBetBb
            | NumericField::OpenToBb => 3,
            NumericField::NStreet | NumericField::NFlop | NumericField::NPlayers => 0,
            _ => 1,
        }
    }

    fn from_pred(pred: &Pred) -> Option<Self> {
        let Pred::And(terms) = pred else { return None };
        let mut candidates: Vec<((NumericField, Option<NumericField>), f64, f64)> = Vec::new();
        for term in terms {
            let Pred::ArithCmp {
                lhs,
                op: op @ (CmpOp::Ge | CmpOp::Le),
                rhs: ArithExpr::Const(limit),
            } = term
            else {
                continue;
            };
            if !limit.is_finite() {
                continue;
            }
            let key = match lhs {
                ArithExpr::Field(f) => (*f, None),
                ArithExpr::Div(a, b) => match (&**a, &**b) {
                    (ArithExpr::Field(a), ArithExpr::Field(b)) => (*a, Some(*b)),
                    _ => continue,
                },
                _ => continue,
            };
            if let Some(entry) = candidates.iter_mut().find(|(k, _, _)| *k == key) {
                match op {
                    CmpOp::Ge => entry.1 = entry.1.max(*limit),
                    _ => entry.2 = entry.2.min(*limit),
                }
            } else {
                let (low, high) = match op {
                    CmpOp::Ge => (*limit, f64::INFINITY),
                    _ => (f64::NEG_INFINITY, *limit),
                };
                candidates.push((key, low, high));
            }
        }
        let mut best: Option<(u8, Self)> = None;
        for ((field, divisor), low, high) in candidates {
            if !low.is_finite() || !high.is_finite() {
                continue;
            }
            // Exact-2 NStreet/NFlop are already guarded in O(1) by DTAG_NSTREET_2 / DTAG_NFLOP_2;
            // never let them shadow a selective stack/SPR/sizing band on the same stat!
            if divisor.is_none()
                && matches!(field, NumericField::NStreet | NumericField::NFlop)
                && (low - 2.0).abs() < 1e-9
                && (high - 2.0).abs() < 1e-9
            {
                continue;
            }
            let prio = Self::field_priority(field, divisor.is_some());
            if best.as_ref().is_none_or(|(bp, _)| prio > *bp) {
                best = Some((
                    prio,
                    Self {
                        field,
                        divisor,
                        low_bits: low.to_bits(),
                        high_bits: high.to_bits(),
                    },
                ));
            }
        }
        best.map(|(_, b)| b)
    }

    #[inline]
    pub(crate) fn eval_expr(
        field: NumericField,
        divisor: Option<NumericField>,
        view: &EvalView<'_>,
    ) -> f64 {
        let mut value = view.read_field(field);
        if let Some(div) = divisor {
            value = arithmetic_ratio(value, view.read_field(div));
        }
        value
    }

    #[inline]
    pub(crate) fn matches(self, view: &EvalView<'_>) -> bool {
        let value = Self::eval_expr(self.field, self.divisor, view);
        value >= f64::from_bits(self.low_bits) && value <= f64::from_bits(self.high_bits)
    }

    #[inline]
    fn matches_term(self, term: &Pred) -> bool {
        let Pred::ArithCmp {
            lhs,
            op: CmpOp::Ge | CmpOp::Le,
            rhs: ArithExpr::Const(limit),
        } = term
        else {
            return false;
        };
        if !limit.is_finite() {
            return false;
        }
        let candidate = match lhs {
            ArithExpr::Field(f) => (*f, None),
            ArithExpr::Div(a, b) => match (&**a, &**b) {
                (ArithExpr::Field(a), ArithExpr::Field(b)) => (*a, Some(*b)),
                _ => return false,
            },
            _ => return false,
        };
        candidate == (self.field, self.divisor)
    }
}

fn extract_fast_mul_cmp(term: &Pred) -> Option<FastMulCmp> {
    let Pred::ArithCmp {
        lhs: ArithExpr::Field(lhs),
        op: op @ (CmpOp::Ge | CmpOp::Gt),
        rhs: ArithExpr::Mul(a, b),
    } = term
    else {
        return None;
    };
    let (factor, rhs) = match (&**a, &**b) {
        (ArithExpr::Const(c), ArithExpr::Field(r)) if c.is_finite() => (*c, *r),
        (ArithExpr::Field(r), ArithExpr::Const(c)) if c.is_finite() => (*c, *r),
        _ => return None,
    };
    Some(FastMulCmp {
        lhs: *lhs,
        rhs,
        factor_bits: factor.to_bits(),
        strict_gt: *op == CmpOp::Gt,
    })
}

fn extract_first_fast_mul_cmp(pred: &Pred) -> Option<FastMulCmp> {
    match pred {
        Pred::And(items) => items.iter().find_map(extract_fast_mul_cmp),
        other => extract_fast_mul_cmp(other),
    }
}

/// Compact member of a deduplicated `OppGroup` sharing an identical exact `opp` predicate.
#[derive(Copy, Clone, Debug)]
pub(crate) struct OppGroupMember {
    pub(crate) slot: usize,
    pub(crate) req_act_tags: u128,
    pub(crate) act_band: Option<NumericBand>,
    #[allow(dead_code)]
    pub(crate) req_act_mask: u8,
    pub(crate) exact_act: bool,
}

/// Up to 32 decision stats sharing the EXACT SAME per-`hero_pos` `opp` predicate (`every_decision=false`, no per-stat filter).
/// Evaluated ONCE per matching decision, incrementing `group_opps[group_id]` once and dispatching actions via O(1) mask!
/// Members live contiguously in `CompiledBatch::group_members_arena` (zero heap pointer indirection per group).
#[derive(Copy, Clone, Debug)]
pub(crate) struct OppGroup {
    pub(crate) req_dec_tags: u128,
    pub(crate) group_id: u32,
    pub(crate) members_start: u32,
    pub(crate) members_len: u8,
    pub(crate) is_single_street: bool,
    pub(crate) req_line_id: u16,
    pub(crate) req_curr_line_id: u16,
    pub(crate) min_nonfold_toks: u8,
    pub(crate) max_nonfold_toks: u8,
    pub(crate) fast_cmp: Option<FastMulCmp>,
    /// Bit `k` set if member `k` (`0..members_len <= 32`) can match `ActionIdx` (`0=Fold, 1=Check, 2=Call, 3=Bet, 4=Raise`).
    pub(crate) act_to_member_mask: [u32; 5],
}

/// Sorted interval band entry inside a `FieldBandIndex`.
pub(crate) struct BandEntry {
    pub(crate) low: f64,
    pub(crate) high: f64,
    pub(crate) prefix_max_high: f64,
    pub(crate) groups: Vec<OppGroup>,
    pub(crate) fallback: Vec<HotDecisionSlot>,
}

/// O(log B + K) sorted interval index for all decision stats constrained by `(field, divisor)` in a bucket.
pub(crate) struct FieldBandIndex {
    pub(crate) field: NumericField,
    pub(crate) divisor: Option<NumericField>,
    pub(crate) common_req_dec_tags: u128,
    pub(crate) supported_by_dec_num: bool,
    pub(crate) supported_by_dec_lines: bool,
    pub(crate) bands: Vec<BandEntry>,
}

/// Sorted threshold entry inside a `MulCmpIndex` (`lhs >= factor * rhs` or `>`).
pub(crate) struct MulCmpEntry {
    pub(crate) factor: f64,
    pub(crate) strict_gt: bool,
    pub(crate) groups: Vec<OppGroup>,
    pub(crate) fallback: Vec<HotDecisionSlot>,
}

/// Monotone threshold index for unbanded `FastMulCmp` stats (`EffStackAtDecisionBb >= v * PotBeforeBb`).
/// Evaluates `lhs` and `rhs` ONCE per decision and stops at the first failing threshold when `rhs > 0`.
pub(crate) struct MulCmpIndex {
    pub(crate) lhs: NumericField,
    pub(crate) rhs: NumericField,
    pub(crate) common_req_dec_tags: u128,
    pub(crate) supported_by_dec_num: bool,
    pub(crate) supported_by_dec_lines: bool,
    pub(crate) entries: Vec<MulCmpEntry>,
}

/// Unbanded stats grouped by `(req_line_id, req_curr_line_id)` so each cached line is tested ONCE per subgroup.
pub(crate) struct LineSubgroup {
    pub(crate) req_line_id: u16,
    pub(crate) req_curr_line_id: u16,
    pub(crate) common_req_dec_tags: u128,
    pub(crate) min_nonfold_toks: u8,
    pub(crate) max_nonfold_toks: u8,
    pub(crate) groups: Vec<OppGroup>,
    pub(crate) fallback: Vec<HotDecisionSlot>,
}

#[derive(Default)]
pub(crate) struct DecisionBucket {
    pub(crate) is_empty: bool,
    pub(crate) field_indices: Vec<FieldBandIndex>,
    pub(crate) mul_cmp_indices: Vec<MulCmpIndex>,
    pub(crate) unbanded_lines: Vec<LineSubgroup>,
}

#[inline]
pub(crate) const fn action_to_idx(a: ActionKind) -> Option<usize> {
    match a {
        ActionKind::Fold => Some(0),
        ActionKind::Check => Some(1),
        ActionKind::Call => Some(2),
        ActionKind::Bet => Some(3),
        ActionKind::Raise | ActionKind::AllIn => Some(4),
        _ => None,
    }
}

#[derive(Hash, Eq, PartialEq)]
struct GlobalOppKey {
    pos_bucket: u8,
    scope: StatScope,
    req_dec_tags: u128,
    req_line_id: u16,
    req_curr_line_id: u16,
    min_nonfold_toks: u8,
    max_nonfold_toks: u8,
    band: Option<NumericBand>,
    fast_cmp: Option<FastMulCmp>,
}

impl DecisionBucket {
    fn build(
        groups: Vec<(Option<NumericBand>, OppGroup)>,
        fallback: Vec<(Option<NumericBand>, HotDecisionSlot)>,
    ) -> Self {
        if groups.is_empty() && fallback.is_empty() {
            return Self {
                is_empty: true,
                field_indices: Vec::new(),
                mul_cmp_indices: Vec::new(),
                unbanded_lines: Vec::new(),
            };
        }
        let mut by_expr: HashMap<
            (NumericField, Option<NumericField>),
            HashMap<NumericBand, (Vec<OppGroup>, Vec<HotDecisionSlot>)>,
        > = HashMap::new();
        let mut by_mul: HashMap<
            (NumericField, NumericField),
            HashMap<(u64, bool), (Vec<OppGroup>, Vec<HotDecisionSlot>)>,
        > = HashMap::new();
        let mut unbanded_by_line: HashMap<(u16, u16), (Vec<OppGroup>, Vec<HotDecisionSlot>)> =
            HashMap::new();

        for (band, g) in groups {
            if let Some(b) = band {
                by_expr
                    .entry((b.field, b.divisor))
                    .or_default()
                    .entry(b)
                    .or_default()
                    .0
                    .push(g);
            } else if let Some(fc) = g.fast_cmp {
                by_mul
                    .entry((fc.lhs, fc.rhs))
                    .or_default()
                    .entry((fc.factor_bits, fc.strict_gt))
                    .or_default()
                    .0
                    .push(g);
            } else {
                unbanded_by_line
                    .entry((g.req_line_id, g.req_curr_line_id))
                    .or_default()
                    .0
                    .push(g);
            }
        }
        for (band, h) in fallback {
            if let Some(b) = band {
                by_expr
                    .entry((b.field, b.divisor))
                    .or_default()
                    .entry(b)
                    .or_default()
                    .1
                    .push(h);
            } else if let Some(fc) = h.fast_cmp {
                by_mul
                    .entry((fc.lhs, fc.rhs))
                    .or_default()
                    .entry((fc.factor_bits, fc.strict_gt))
                    .or_default()
                    .1
                    .push(h);
            } else {
                unbanded_by_line
                    .entry((h.req_line_id, h.req_curr_line_id))
                    .or_default()
                    .1
                    .push(h);
            }
        }

        let mut field_indices: Vec<FieldBandIndex> = Vec::with_capacity(by_expr.len());
        for ((field, divisor), band_map) in by_expr {
            let mut bands: Vec<BandEntry> = band_map
                .into_iter()
                .map(|(b, (gs, fb))| BandEntry {
                    low: f64::from_bits(b.low_bits),
                    high: f64::from_bits(b.high_bits),
                    prefix_max_high: f64::from_bits(b.high_bits),
                    groups: gs,
                    fallback: fb,
                })
                .collect();
            bands.sort_unstable_by(|a, b| {
                a.low
                    .total_cmp(&b.low)
                    .then_with(|| a.high.total_cmp(&b.high))
            });
            let mut run_max = f64::NEG_INFINITY;
            let mut common = u128::MAX;
            let mut any = false;
            for b in &mut bands {
                if b.high > run_max {
                    run_max = b.high;
                }
                b.prefix_max_high = run_max;
                for g in &b.groups {
                    common &= g.req_dec_tags;
                    any = true;
                }
                for h in &b.fallback {
                    common &= h.req_dec_tags;
                    any = true;
                }
            }
            if !any {
                common = 0;
            }
            let supported_by_dec_num = field_supported_by_dec_num_sidecar(field)
                && divisor.is_none_or(field_supported_by_dec_num_sidecar);
            let supported_by_dec_lines = field_supported_by_reconstruct_lines(field)
                && divisor.is_none_or(field_supported_by_reconstruct_lines);
            field_indices.push(FieldBandIndex {
                field,
                divisor,
                common_req_dec_tags: common,
                supported_by_dec_num,
                supported_by_dec_lines,
                bands,
            });
        }

        let mut mul_cmp_indices: Vec<MulCmpIndex> = Vec::with_capacity(by_mul.len());
        for ((lhs, rhs), map) in by_mul {
            let mut entries: Vec<MulCmpEntry> = map
                .into_iter()
                .map(|((fbits, strict_gt), (gs, fb))| MulCmpEntry {
                    factor: f64::from_bits(fbits),
                    strict_gt,
                    groups: gs,
                    fallback: fb,
                })
                .collect();
            entries.sort_unstable_by(|a, b| {
                a.factor
                    .total_cmp(&b.factor)
                    .then_with(|| a.strict_gt.cmp(&b.strict_gt))
            });
            let mut common = u128::MAX;
            let mut any = false;
            for e in &entries {
                for g in &e.groups {
                    common &= g.req_dec_tags;
                    any = true;
                }
                for h in &e.fallback {
                    common &= h.req_dec_tags;
                    any = true;
                }
            }
            if !any {
                common = 0;
            }
            let supported_by_dec_num =
                field_supported_by_dec_num_sidecar(lhs) && field_supported_by_dec_num_sidecar(rhs);
            let supported_by_dec_lines = field_supported_by_reconstruct_lines(lhs)
                && field_supported_by_reconstruct_lines(rhs);
            mul_cmp_indices.push(MulCmpIndex {
                lhs,
                rhs,
                common_req_dec_tags: common,
                supported_by_dec_num,
                supported_by_dec_lines,
                entries,
            });
        }

        let mut unbanded_lines: Vec<LineSubgroup> = unbanded_by_line
            .into_iter()
            .map(|((req_line_id, req_curr_line_id), (gs, fb))| {
                let mut common = u128::MAX;
                let mut min_nf = 255u8;
                let mut max_nf = 0u8;
                let mut any = false;
                for g in &gs {
                    common &= g.req_dec_tags;
                    min_nf = min_nf.min(g.min_nonfold_toks);
                    max_nf = max_nf.max(g.max_nonfold_toks);
                    any = true;
                }
                for h in &fb {
                    common &= h.req_dec_tags;
                    min_nf = min_nf.min(h.min_nonfold_toks);
                    max_nf = max_nf.max(h.max_nonfold_toks);
                    any = true;
                }
                if !any {
                    common = 0;
                    min_nf = 0;
                    max_nf = 255;
                }
                LineSubgroup {
                    req_line_id,
                    req_curr_line_id,
                    common_req_dec_tags: common,
                    min_nonfold_toks: min_nf,
                    max_nonfold_toks: max_nf,
                    groups: gs,
                    fallback: fb,
                }
            })
            .collect();
        unbanded_lines.sort_unstable_by_key(|s| (s.req_line_id, s.req_curr_line_id));

        Self {
            is_empty: false,
            field_indices,
            mul_cmp_indices,
            unbanded_lines,
        }
    }
}

/// Evaluates a deduplicated current-street `LinePattern` at most ONCE per decision without requiring `&DecisionCtx`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_cached_curr_line_by_end(
    id: u16,
    cached_curr_lines: &[LinePattern],
    curr_line_cache: &mut [u32],
    dec_epoch: u32,
    st_u8: u8,
    street_tok_end: usize,
    scratch: &HandScratch,
    hero_seat: u8,
    allin_mode: AllInMode,
) -> bool {
    let idx = id as usize;
    let Some(pat) = cached_curr_lines.get(idx) else {
        return false;
    };
    let tag = dec_epoch << 1;
    if tag != 0 {
        if let Some(&entry) = curr_line_cache.get(idx) {
            if (entry & !1u32) == tag {
                return (entry & 1u32) != 0;
            }
        }
    }
    let st_idx = (st_u8 as usize).min(3);
    let end = street_tok_end.min(scratch.street_tokens[st_idx].len());
    let toks = &scratch.street_tokens[st_idx][..end];
    let ok = eval_line_pattern(
        pat,
        toks,
        hero_seat,
        scratch.pfa_seat,
        allin_mode,
        &scratch.seat_positions,
    );
    if tag != 0 {
        if let Some(slot) = curr_line_cache.get_mut(idx) {
            *slot = tag | u32::from(ok);
        }
    }
    ok
}

/// Evaluates a deduplicated current-street `LinePattern` at most ONCE per decision.
#[inline]
#[allow(clippy::too_many_arguments)]
fn eval_cached_curr_line(
    id: u16,
    cached_curr_lines: &[LinePattern],
    curr_line_cache: &mut [u32],
    dec_epoch: u32,
    dec: &DecisionCtx,
    scratch: &HandScratch,
    hero_seat: u8,
    allin_mode: AllInMode,
) -> bool {
    eval_cached_curr_line_by_end(
        id,
        cached_curr_lines,
        curr_line_cache,
        dec_epoch,
        dec.street as u8,
        dec.street_tok_end,
        scratch,
        hero_seat,
        allin_mode,
    )
}

fn extract_req_curr_line(
    pred: &Pred,
    scope_street: Street,
    pool: &mut Vec<LinePattern>,
) -> Option<u16> {
    match pred {
        Pred::And(items) => {
            for it in items {
                if let Some(id) = extract_req_curr_line(it, scope_street, pool) {
                    return Some(id);
                }
            }
            None
        }
        Pred::LineMatch(pat)
            if !pat.cross_street
                && !matches!(pat.anchor, LineAnchor::DecisionFullLine { .. })
                && (pat.street == Some(scope_street) || pat.street.is_none()) =>
        {
            let id = intern_line_pattern(pool, pat);
            (id != u16::MAX).then_some(id)
        }
        _ => None,
    }
}

/// Extract sound action fast-rejection guard from `def.act` (for Frequency/Count stats).
/// Returns `(req_act_mask, req_act_tags, act_band, exact_act)`.
fn extract_act_guard(pred: &Pred) -> (u8, u128, Option<NumericBand>, bool) {
    match pred {
        Pred::ActionIs(m) => (m.0, 0, None, true),
        Pred::And(items) => {
            let mut act_mask = 0x1Fu8;
            let mut has_act = false;
            let mut tags = 0u128;
            let band = NumericBand::from_pred(pred);
            let mut exact = true;
            for it in items {
                match it {
                    Pred::ActionIs(m) => {
                        act_mask &= m.0;
                        has_act = true;
                    }
                    Pred::HeroLastActionOnStreet => tags |= DTAG_IS_LAST_FOR_HERO,
                    Pred::LastNonFoldActionOnStreet => tags |= DTAG_IS_LAST_NONFOLD,
                    Pred::IsModeAllIn => tags |= DTAG_IS_MODE_ALLIN,
                    Pred::Not(inner) if matches!(inner.as_ref(), Pred::IsModeAllIn) => {
                        tags |= DTAG_NOT_MODE_ALLIN;
                    }
                    other => {
                        if band.is_some_and(|b| b.matches_term(other)) {
                            // covered by act_band
                        } else {
                            let (t, pm, ex) = extract_dec_guard(other);
                            tags |= t;
                            if !ex || pm != 0 {
                                exact = false;
                            }
                        }
                    }
                }
            }
            (if has_act { act_mask } else { 0 }, tags, band, exact)
        }
        _ => (0, 0, None, false),
    }
}

/// Check if every conjunct of `opp` is 100% covered by `(req_dec_tags, req_pos_mask, band, fast_cmp, req_prior_line, req_curr_line)`.
fn opp_is_exact_with_guards(
    pred: &Pred,
    scope_street: Option<Street>,
    band: Option<NumericBand>,
    fast_cmp: Option<FastMulCmp>,
    prior_pat: Option<&LinePattern>,
    curr_pat: Option<&LinePattern>,
    pos_mask_valid: bool,
) -> bool {
    if !pos_mask_valid {
        return false;
    }
    let check_term = |term: &Pred, nflop_eq2: bool, nstreet_eq2: bool| -> bool {
        if band.is_some_and(|b| b.matches_term(term)) {
            return true;
        }
        if fast_cmp.is_some() && extract_fast_mul_cmp(term) == fast_cmp {
            return true;
        }
        if let Pred::ArithCmp {
            lhs: ArithExpr::Field(f),
            op: CmpOp::Ge | CmpOp::Le,
            rhs: ArithExpr::Const(v),
        } = term
        {
            if *v == 2.0 {
                if (*f == NumericField::NFlop && nflop_eq2)
                    || (*f == NumericField::NStreet && nstreet_eq2)
                {
                    return true;
                }
            }
        }
        if let Pred::LineMatch(pat) = term {
            if prior_pat.is_some_and(|p| p == pat) {
                return true;
            }
            if scope_street.is_some() && curr_pat.is_some_and(|p| p == pat) {
                return true;
            }
            return false;
        }
        let (_, _, ex) = extract_dec_guard(term);
        ex
    };
    match pred {
        Pred::And(items) => {
            let mut nflop_ge2 = false;
            let mut nflop_le2 = false;
            let mut nstreet_ge2 = false;
            let mut nstreet_le2 = false;
            for item in items {
                if let Pred::ArithCmp {
                    lhs: ArithExpr::Field(f),
                    op,
                    rhs: ArithExpr::Const(v),
                } = item
                {
                    if *v == 2.0 {
                        match (*f, *op) {
                            (NumericField::NFlop, CmpOp::Ge) => nflop_ge2 = true,
                            (NumericField::NFlop, CmpOp::Le) => nflop_le2 = true,
                            (NumericField::NStreet, CmpOp::Ge) => nstreet_ge2 = true,
                            (NumericField::NStreet, CmpOp::Le) => nstreet_le2 = true,
                            _ => {}
                        }
                    }
                }
            }
            let nflop_eq2 = nflop_ge2 && nflop_le2;
            let nstreet_eq2 = nstreet_ge2 && nstreet_le2;
            items.iter().all(|it| check_term(it, nflop_eq2, nstreet_eq2))
        }
        other => check_term(other, false, false),
    }
}

/// Extracts sound `(min_nonfold_toks, max_nonfold_toks)` bounds on `dec.street_nonfold_tok_end`
/// for a single-street `LineMatch` on `scope_street` (strictly before Hero's decision).
fn extract_curr_street_tok_bounds(pred: &Pred, scope_street: Street) -> (u8, u8) {
    match pred {
        Pred::And(items) => {
            let mut lo = 0u8;
            let mut hi = 255u8;
            for it in items {
                let (a, b) = extract_curr_street_tok_bounds(it, scope_street);
                lo = lo.max(a);
                hi = hi.min(b);
            }
            (lo, hi)
        }
        Pred::LineMatch(pat)
            if !pat.cross_street && (pat.street == Some(scope_street) || pat.street.is_none()) =>
        {
            if pat.steps.iter().any(|s| s.action == LineAction::Fold) {
                return (0, 255);
            }
            let len = pat.steps.len().min(255) as u8;
            match pat.anchor {
                LineAnchor::Exact => (len, len),
                LineAnchor::Prefix
                | LineAnchor::Suffix
                | LineAnchor::Contains
                | LineAnchor::Contiguous
                | LineAnchor::CrossStreetContiguousSuffix
                | LineAnchor::Subsequence
                | LineAnchor::ExactThenOppCalls => (len, 255),
                LineAnchor::DecisionFullLine { .. } => (0, 255),
            }
        }
        _ => (0, 255),
    }
}

fn intern_line_pattern(pool: &mut Vec<LinePattern>, pat: &LinePattern) -> u16 {
    if let Some(pos) = pool.iter().position(|p| p == pat) {
        return pos as u16;
    }
    if pool.len() >= (u16::MAX as usize) {
        return u16::MAX;
    }
    let idx = pool.len() as u16;
    pool.push(pat.clone());
    idx
}

#[inline]
pub(crate) fn eval_cached_prior_line(
    id: u16,
    cached_lines: &[LinePattern],
    line_cache: &mut [u32],
    line_epoch: u32,
    scratch: &HandScratch,
    hero_seat: u8,
    allin_mode: AllInMode,
) -> bool {
    let idx = id as usize;
    let Some(pat) = cached_lines.get(idx) else {
        return false;
    };
    let tag = line_epoch << 1;
    if tag != 0 {
        if let Some(&entry) = line_cache.get(idx) {
            if (entry & !1u32) == tag {
                return (entry & 1u32) != 0;
            }
        }
    }
    let st_idx = pat.street.map_or(0, |s| (s as usize).min(3));
    let ok = eval_line_pattern(
        pat,
        &scratch.street_tokens[st_idx],
        hero_seat,
        scratch.pfa_seat,
        allin_mode,
        &scratch.seat_positions,
    );
    if tag != 0 {
        if let Some(slot) = line_cache.get_mut(idx) {
            *slot = tag | u32::from(ok);
        }
    }
    ok
}

fn scope_max_prior_street(scope: StatScope) -> Option<u8> {
    match scope {
        StatScope::Flop | StatScope::Postflop => Some(0),
        StatScope::Turn => Some(1),
        StatScope::River => Some(2),
        _ => None,
    }
}

fn extract_req_prior_line(
    pred: &Pred,
    max_prior_street: u8,
    pool: &mut Vec<LinePattern>,
) -> Option<(u8, u16)> {
    match pred {
        Pred::And(items) => {
            let mut best: Option<(u8, u16)> = None;
            for it in items {
                if let Some((st, id)) = extract_req_prior_line(it, max_prior_street, pool) {
                    if best.is_none_or(|(bst, _)| st > bst) {
                        best = Some((st, id));
                    }
                }
            }
            best
        }
        Pred::LineMatch(pat) => {
            if !pat.cross_street && !matches!(pat.anchor, LineAnchor::DecisionFullLine { .. }) {
                if let Some(st) = pat.street {
                    let st_u8 = st as u8;
                    if st_u8 <= max_prior_street {
                        let id = intern_line_pattern(pool, pat);
                        if id != u16::MAX {
                            return Some((st_u8, id));
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// Extract sound conjunctive fast-rejection guard bits from a decision-scope `opp` predicate.
/// Returns `(req_dec_tags, req_pos_mask, all_clauses_captured)`.
fn extract_dec_guard(pred: &Pred) -> (u128, u16, bool) {
    match pred {
        Pred::True => (0, 0, true),
        Pred::And(items) => {
            let mut tags = 0u128;
            let mut pos_mask = 0u16;
            let mut all_exact = true;
            let mut nflop_ge2 = false;
            let mut nflop_le2 = false;
            let mut nstreet_ge2 = false;
            let mut nstreet_le2 = false;
            for item in items {
                if let Pred::ArithCmp {
                    lhs: ArithExpr::Field(f),
                    op,
                    rhs: ArithExpr::Const(v),
                } = item
                {
                    if *v == 2.0 {
                        match (*f, *op) {
                            (NumericField::NFlop, CmpOp::Ge) => nflop_ge2 = true,
                            (NumericField::NFlop, CmpOp::Le) => nflop_le2 = true,
                            (NumericField::NStreet, CmpOp::Ge) => nstreet_ge2 = true,
                            (NumericField::NStreet, CmpOp::Le) => nstreet_le2 = true,
                            _ => {}
                        }
                    }
                }
                let (t, pm, ex) = extract_dec_guard(item);
                tags |= t;
                if pm != 0 {
                    pos_mask = if pos_mask == 0 { pm } else { pos_mask & pm };
                    all_exact &= pos_mask != 0;
                }
                if !ex {
                    all_exact = false;
                }
            }
            if nflop_ge2 && nflop_le2 {
                tags |= DTAG_NFLOP_2;
            }
            if nstreet_ge2 && nstreet_le2 {
                tags |= DTAG_NSTREET_2;
            }
            (tags, pos_mask, all_exact)
        }
        Pred::Or(items) if !items.is_empty() => {
            if items.len() == 2 {
                let is_to_call_gt0 = |p: &Pred| {
                    matches!(
                        p,
                        Pred::ArithCmp {
                            lhs: ArithExpr::Field(NumericField::ToCallBb),
                            op: CmpOp::Gt,
                            rhs: ArithExpr::Const(x),
                        } if *x == 0.0
                    )
                };
                let is_not_check = |p: &Pred| {
                    matches!(
                        p,
                        Pred::Not(inner) if matches!(inner.as_ref(), Pred::ActionIs(m) if *m == ActionMask::CHECK)
                    )
                };
                if (is_to_call_gt0(&items[0]) && is_not_check(&items[1]))
                    || (is_to_call_gt0(&items[1]) && is_not_check(&items[0]))
                {
                    return (DTAG_PF_FOLD_OPP, 0, true);
                }
            }
            let mut common_tags = u128::MAX;
            let mut union_pos = 0u16;
            let mut all_have_pos = true;
            for item in items {
                let (t, pm, _) = extract_dec_guard(item);
                common_tags &= t;
                if pm == 0 {
                    all_have_pos = false;
                } else {
                    union_pos |= pm;
                }
            }
            (common_tags, if all_have_pos { union_pos } else { 0 }, false)
        }
        Pred::Unopened => (DTAG_UNOPENED, 0, true),
        Pred::IsPfa => (DTAG_IS_PFA, 0, true),
        Pred::PotTypeIs(pt) => match pt {
            PotType::Limp => (DTAG_POT_LIMP, 0, true),
            PotType::Srp => (DTAG_POT_SRP, 0, true),
            PotType::Iso => (DTAG_POT_UNOPENED, 0, true),
            PotType::ThreeBetPot => (DTAG_POT_3BP, 0, true),
            PotType::FourBetPlusPot => (DTAG_POT_4BP, 0, true),
        },
        Pred::IsCash => (DTAG_IS_CASH, 0, true),
        Pred::IsTournament => (DTAG_IS_TOURN, 0, true),
        Pred::IsPko => (DTAG_IS_PKO, 0, true),
        Pred::SawFlop => (DTAG_SAW_FLOP, 0, true),
        Pred::SawTurn => (DTAG_SAW_TURN, 0, true),
        Pred::SawRiver => (DTAG_SAW_RIVER, 0, true),
        Pred::Vpip => (DTAG_HERO_VPIP, 0, true),
        Pred::Pfr => (DTAG_HERO_PFR, 0, true),
        Pred::Not(inner) => match inner.as_ref() {
            Pred::IsPfa => (DTAG_NOT_PFA, 0, true),
            Pred::PfaAllIn => (DTAG_NOT_PFA_ALLIN, 0, true),
            Pred::PfaBefore => (DTAG_NOT_PFA_BEFORE, 0, true),
            Pred::HeroActedBeforeOnStreet => (DTAG_NTH_0, 0, true),
            Pred::HeroPosIn(m) if *m == pos_bit(Position::Bb) => (DTAG_NOT_BB, 0, true),
            Pred::PotTypeIs(PotType::Limp) => (DTAG_NOT_LIMP_POT, 0, true),
            Pred::Walk => (DTAG_NOT_WALK, 0, true),
            Pred::FacingAllIn => (DTAG_NOT_FACING_ALLIN, 0, true),
            Pred::NoRaiseBeforeOnStreet => (DTAG_HAS_RAISE_BEFORE, 0, true),
            Pred::CallIsAllIn => (DTAG_NOT_CALL_IS_ALLIN, 0, true),
            Pred::IsModeAllIn => (DTAG_NOT_MODE_ALLIN, 0, true),
            Pred::HeroPrevOnStreet(HeroPrevMatch::HasCall) => (DTAG_PREV_NO_CALL, 0, true),
            _ => (0, 0, false),
        },
        Pred::FacingAllIn => (DTAG_FACING_ALLIN, 0, true),
        Pred::FacingShortAllIn => (DTAG_FACING_SHORT_ALLIN, 0, true),
        Pred::CallIsAllIn => (DTAG_CALL_IS_ALLIN, 0, true),
        Pred::IsModeAllIn => (DTAG_IS_MODE_ALLIN, 0, true),
        Pred::IsHuStreet => (DTAG_NSTREET_2, 0, true),
        Pred::HeroActedBeforeOnStreet => (DTAG_NTH_GE1, 0, true),
        Pred::HeroLastActionOnStreet => (DTAG_IS_LAST_FOR_HERO, 0, true),
        Pred::LastNonFoldActionOnStreet => (DTAG_IS_LAST_NONFOLD, 0, true),
        Pred::RaiseAvail => (DTAG_RAISE_AVAIL, 0, true),
        Pred::NaiRaiseAvail => (DTAG_NAI_RAISE_AVAIL, 0, true),
        Pred::FullRaiseAvail => (DTAG_FULL_RAISE_AVAIL, 0, true),
        Pred::AggrIsPfa => (DTAG_AGGR_IS_PFA, 0, true),
        Pred::IsIpAll => (DTAG_IS_IP_ALL, 0, true),
        Pred::IsOopAll => (DTAG_IS_OOP_ALL, 0, true),
        Pred::IsIpVpiped => (DTAG_IS_IP_VPIPED, 0, true),
        Pred::IsOopVpiped => (DTAG_IS_OOP_VPIPED, 0, true),
        Pred::PfaIn => (DTAG_PFA_IN, 0, true),
        Pred::PfaBefore => (DTAG_PFA_BEFORE, 0, true),
        Pred::OpenFirstIn => (DTAG_OPEN_FIRST_IN, 0, true),
        Pred::NoRaiseBeforeOnStreet => (DTAG_NO_RAISE_BEFORE, 0, true),
        Pred::IsFirstRaiseOnStreet => (DTAG_IS_FIRST_RAISE_ON_STREET, 0, true),
        Pred::HeroPosIn(m) => {
            if *m == 0 || (*m & STRADDLE_POS_BIT) != 0 {
                (0, 0, false)
            } else {
                (0, *m, true)
            }
        }
        Pred::HeroPrevOnStreet(HeroPrevMatch::Empty) => (DTAG_NTH_0, 0, true),
        Pred::HeroPrevOnStreet(HeroPrevMatch::Check) => (DTAG_PREV_ONLY_CHECK, 0, true),
        Pred::HeroPrevOnStreet(HeroPrevMatch::EmptyOrCheck) => (DTAG_PREV_EMPTY_OR_CHECK, 0, true),
        Pred::HeroPrevOnStreet(HeroPrevMatch::HasBetOrRaise) => {
            (DTAG_PREV_HAS_BET_RAISE, 0, true)
        }
        Pred::HeroPrevOnStreet(HeroPrevMatch::HasCall) => (DTAG_PREV_HAS_CALL, 0, true),
        Pred::HeroPrevOnStreet(HeroPrevMatch::NonEmpty) => (DTAG_PREV_NON_EMPTY, 0, true),
        Pred::ArithCmp {
            lhs: ArithExpr::Field(f),
            op,
            rhs: ArithExpr::Const(v),
        } => match (*f, *op, *v) {
            (NumericField::NBets, CmpOp::Eq, x) if x == 0.0 => (DTAG_NBETS_0, 0, true),
            (NumericField::NBets, CmpOp::Eq, x) if x == 1.0 => (DTAG_NBETS_1, 0, true),
            (NumericField::NBets, CmpOp::Eq, x) if x == 2.0 => (DTAG_NBETS_2, 0, true),
            (NumericField::NBets, CmpOp::Eq, x) if x == 3.0 => (DTAG_NBETS_3, 0, true),
            (NumericField::NBets, CmpOp::Ge, x) if x == 1.0 => (DTAG_NBETS_GE1, 0, true),
            (NumericField::NBets, CmpOp::Ge, x) if x == 2.0 => (DTAG_NBETS_GE2, 0, true),
            (NumericField::ActionNumOnStreet, CmpOp::Eq, x) if x == 0.0 => (DTAG_NTH_0, 0, true),
            (NumericField::ActionNumOnStreet, CmpOp::Eq, x) if x == 1.0 => (DTAG_NTH_1, 0, true),
            (NumericField::ActionNumOnStreet, CmpOp::Ge, x) if x == 1.0 => (DTAG_NTH_GE1, 0, true),
            (NumericField::NCallers, CmpOp::Eq, x) if x == 0.0 => (DTAG_NCALLERS_0, 0, true),
            (NumericField::NCallers, CmpOp::Ge, x) if x == 1.0 => (DTAG_NCALLERS_GE1, 0, true),
            (NumericField::NChecked, CmpOp::Eq, x) if x == 0.0 => (DTAG_NCHECKED_0, 0, true),
            (NumericField::NChecked, CmpOp::Ge, x) if x == 1.0 => (DTAG_NCHECKED_GE1, 0, true),
            (NumericField::NShortAllins, CmpOp::Eq, x) if x == 0.0 => (DTAG_NSHORT_0, 0, true),
            (NumericField::HeroPreflopRaiseLevel, CmpOp::Eq, x) if x == 1.0 => {
                (DTAG_PF_RLEV_1, 0, true)
            }
            (NumericField::HeroPreflopRaiseLevel, CmpOp::Eq, x) if x == 2.0 => {
                (DTAG_PF_RLEV_2, 0, true)
            }
            (NumericField::NFlop, CmpOp::Eq, x) if x == 2.0 => (DTAG_NFLOP_2, 0, true),
            (NumericField::NFlop, CmpOp::Ge, x) if x == 3.0 => (DTAG_NFLOP_MW, 0, true),
            (NumericField::NStreet, CmpOp::Eq, x) if x == 2.0 => (DTAG_NSTREET_2, 0, true),
            (NumericField::NStreet, CmpOp::Ge, x) if x == 3.0 => (DTAG_NSTREET_MW, 0, true),
            (NumericField::PreflopRaises, CmpOp::Ge, x) if x == 1.0 => (DTAG_NOT_LIMP_POT, 0, true),
            (NumericField::ToCallBb, CmpOp::Gt, x) if x == 0.0 => (DTAG_FACING_BET, 0, true),
            (NumericField::ToCallBb, CmpOp::Eq, x) if x == 0.0 => (DTAG_NOT_FACING_BET, 0, true),
            (NumericField::FacingBetBb, CmpOp::Gt, x) if x == 0.0 => (DTAG_FACING_BET, 0, false),
            (NumericField::FacingBetBb, CmpOp::Eq, x) if x == 0.0 => {
                (DTAG_NOT_FACING_BET, 0, false)
            }
            (NumericField::NbFlop, CmpOp::Ge, x) if x == 1.0 => (DTAG_NBFLOP_GE1, 0, true),
            (NumericField::NbFlop, CmpOp::Ge, x) if x == 2.0 => (DTAG_NBFLOP_GE2, 0, true),
            (NumericField::NbTurn, CmpOp::Ge, x) if x == 1.0 => (DTAG_NBTURN_GE1, 0, true),
            (NumericField::NbTurn, CmpOp::Ge, x) if x == 2.0 => (DTAG_NBTURN_GE2, 0, true),
            _ => (0, 0, false),
        },
        Pred::LineMatch(pat) => {
            if pat.cross_street {
                return (0, 0, false);
            }
            let Some(st) = pat.street else {
                return (0, 0, false);
            };
            let mut tags = 0u128;
            let has_aggr = pat.steps.iter().any(|s| {
                matches!(
                    s.action,
                    LineAction::Bet | LineAction::Raise | LineAction::BetOrRaise
                )
            });
            let aggr_cnt = pat
                .steps
                .iter()
                .filter(|s| {
                    matches!(
                        s.action,
                        LineAction::Bet | LineAction::Raise | LineAction::BetOrRaise
                    )
                })
                .count();
            match st {
                Street::Preflop => {
                    if has_aggr {
                        tags |= DTAG_PF_AGGR_GE1;
                        if aggr_cnt >= 2 {
                            tags |= DTAG_PF_AGGR_GE2;
                        }
                    }
                }
                Street::Flop => {
                    tags |= DTAG_SAW_FLOP;
                    if has_aggr {
                        tags |= DTAG_NBFLOP_GE1;
                        if aggr_cnt >= 2 {
                            tags |= DTAG_NBFLOP_GE2;
                        }
                    }
                }
                Street::Turn => {
                    tags |= DTAG_SAW_TURN;
                    if has_aggr {
                        tags |= DTAG_NBTURN_GE1;
                        if aggr_cnt >= 2 {
                            tags |= DTAG_NBTURN_GE2;
                        }
                    }
                }
                Street::River => {
                    tags |= DTAG_SAW_RIVER;
                }
                _ => {}
            }
            (tags, 0, false)
        }
        _ => (0, 0, false),
    }
}

#[inline]
pub(crate) fn compute_dec_tags(
    hand: &HandRec,
    dec: &DecisionCtx,
    player: &PlayerHandRec,
    scratch: &HandScratch,
    allin_mode: AllInMode,
) -> u128 {
    let mut t = 0u128;
    match dec.n_bets {
        0 => t |= DTAG_NBETS_0,
        1 => t |= DTAG_NBETS_1 | DTAG_NBETS_GE1,
        2 => t |= DTAG_NBETS_2 | DTAG_NBETS_GE1 | DTAG_NBETS_GE2,
        3 => t |= DTAG_NBETS_3 | DTAG_NBETS_GE1 | DTAG_NBETS_GE2,
        _ => t |= DTAG_NBETS_GE1 | DTAG_NBETS_GE2,
    }
    if dec.unopened {
        t |= DTAG_UNOPENED;
    }
    if scratch.pfa_seat == player.seat_idx {
        t |= DTAG_IS_PFA;
    } else {
        t |= DTAG_NOT_PFA;
    }
    if dec.raise_avail {
        t |= DTAG_RAISE_AVAIL;
    }
    if dec.nai_raise_avail {
        t |= DTAG_NAI_RAISE_AVAIL;
    }
    if dec.nth == 0 {
        t |= DTAG_NTH_0 | DTAG_PREV_EMPTY_OR_CHECK;
    } else {
        t |= DTAG_NTH_GE1;
        if dec.nth == 1 {
            t |= DTAG_NTH_1;
        }
    }
    if dec.n_callers == 0 {
        t |= DTAG_NCALLERS_0;
    } else {
        t |= DTAG_NCALLERS_GE1;
    }
    if dec.n_checked == 0 {
        t |= DTAG_NCHECKED_0;
    } else {
        t |= DTAG_NCHECKED_GE1;
    }
    if dec.aggr_is_pfa {
        t |= DTAG_AGGR_IS_PFA;
    }
    if (dec.hero_prev_flags & PREV_ONLY_CHECK) != 0 {
        t |= DTAG_PREV_ONLY_CHECK | DTAG_PREV_EMPTY_OR_CHECK;
    }
    if (dec.hero_prev_flags & (PREV_HAS_BET | PREV_HAS_RAISE)) != 0 {
        t |= DTAG_PREV_HAS_BET_RAISE;
    }
    if dec.is_ip_all {
        t |= DTAG_IS_IP_ALL;
    }
    if dec.is_oop_all {
        t |= DTAG_IS_OOP_ALL;
    }
    if dec.pfa_in {
        t |= DTAG_PFA_IN;
    }
    if !dec.pfa_allin {
        t |= DTAG_NOT_PFA_ALLIN;
    }
    if dec.pfa_before {
        t |= DTAG_PFA_BEFORE;
    } else {
        t |= DTAG_NOT_PFA_BEFORE;
    }
    if scratch.open_first_in == Some(true) {
        t |= DTAG_OPEN_FIRST_IN;
    }
    if dec.n_bets == 0 && dec.n_short == 0 {
        t |= DTAG_NO_RAISE_BEFORE;
    } else {
        t |= DTAG_HAS_RAISE_BEFORE;
    }
    let is_facing_ai = match allin_mode {
        AllInMode::Strict => dec.facing_allin,
        AllInMode::H2n15Bb => dec.facing_h2n_allin,
    };
    if is_facing_ai {
        t |= DTAG_FACING_ALLIN;
    } else {
        t |= DTAG_NOT_FACING_ALLIN;
    }
    if dec.n_street == 2 {
        t |= DTAG_NSTREET_2;
    } else if dec.n_street >= 3 {
        t |= DTAG_NSTREET_MW;
    }
    if dec.hero_pf_raise_level == 1 {
        t |= DTAG_PF_RLEV_1;
    } else if dec.hero_pf_raise_level == 2 {
        t |= DTAG_PF_RLEV_2;
    }
    if player.position != Position::Bb as u8 {
        t |= DTAG_NOT_BB;
    }
    if scratch.pf_raises > 0 {
        t |= DTAG_NOT_LIMP_POT;
    }
    match scratch.pot_type() {
        PotType::Limp => t |= DTAG_POT_LIMP,
        PotType::Srp => t |= DTAG_POT_SRP,
        PotType::Iso => t |= DTAG_POT_UNOPENED,
        PotType::ThreeBetPot => t |= DTAG_POT_3BP,
        PotType::FourBetPlusPot => t |= DTAG_POT_4BP,
    }
    let nf = scratch.n_street_start[1];
    if nf == 2 {
        t |= DTAG_NFLOP_2;
    } else if nf >= 3 {
        t |= DTAG_NFLOP_MW;
    }
    let fmt = GameFormat::from_u8(hand.format);
    if !fmt.is_tournament() {
        t |= DTAG_IS_CASH;
    } else {
        t |= DTAG_IS_TOURN;
    }
    if hand.has_bounty() {
        t |= DTAG_IS_PKO;
    }
    if scratch.saw_flop {
        t |= DTAG_SAW_FLOP;
    }
    if scratch.saw_turn {
        t |= DTAG_SAW_TURN;
    }
    if scratch.saw_river {
        t |= DTAG_SAW_RIVER;
    }
    if dec.to_call > 0 {
        t |= DTAG_FACING_BET;
    } else {
        t |= DTAG_NOT_FACING_BET;
    }
    if scratch.vpip {
        t |= DTAG_HERO_VPIP;
    }
    if scratch.pfr {
        t |= DTAG_HERO_PFR;
    }
    if !scratch.is_walk {
        t |= DTAG_NOT_WALK;
    }
    if scratch.aggr_count_street[0] >= 1 {
        t |= DTAG_PF_AGGR_GE1;
        if scratch.aggr_count_street[0] >= 2 {
            t |= DTAG_PF_AGGR_GE2;
        }
    }
    if scratch.aggr_count_street[1] >= 1 {
        t |= DTAG_NBFLOP_GE1;
        if scratch.aggr_count_street[1] >= 2 {
            t |= DTAG_NBFLOP_GE2;
        }
    }
    if scratch.aggr_count_street[2] >= 1 {
        t |= DTAG_NBTURN_GE1;
        if scratch.aggr_count_street[2] >= 2 {
            t |= DTAG_NBTURN_GE2;
        }
    }
    if dec.is_last_for_hero_on_street {
        t |= DTAG_IS_LAST_FOR_HERO;
    }
    if dec.is_last_nonfold_on_street {
        t |= DTAG_IS_LAST_NONFOLD;
    }
    let call_ai = match allin_mode {
        AllInMode::Strict => dec.call_is_allin,
        AllInMode::H2n15Bb => dec.call_is_h2n_allin,
    };
    if call_ai {
        t |= DTAG_CALL_IS_ALLIN;
    } else {
        t |= DTAG_NOT_CALL_IS_ALLIN;
    }
    if dec.n_short == 0 {
        t |= DTAG_NSHORT_0;
    }
    if dec.is_ip_vpiped {
        t |= DTAG_IS_IP_VPIPED;
    }
    if dec.is_oop_vpiped {
        t |= DTAG_IS_OOP_VPIPED;
    }
    if dec.full_raise_avail {
        t |= DTAG_FULL_RAISE_AVAIL;
    }
    if dec.facing_short_allin {
        t |= DTAG_FACING_SHORT_ALLIN;
    }
    if dec.had_raise_on_street {
        t |= DTAG_HAD_RAISE_ON_STREET;
    } else {
        t |= DTAG_IS_FIRST_RAISE_ON_STREET;
    }
    if (dec.hero_prev_flags & PREV_HAS_CALL) != 0 {
        t |= DTAG_PREV_HAS_CALL;
    } else {
        t |= DTAG_PREV_NO_CALL;
    }
    if dec.nth > 0 {
        t |= DTAG_PREV_NON_EMPTY;
    }
    if dec.to_call > 0 || dec.action != ActionKind::Check {
        t |= DTAG_PF_FOLD_OPP;
    }
    if dec.is_mode_allin(allin_mode) {
        t |= DTAG_IS_MODE_ALLIN;
    } else {
        t |= DTAG_NOT_MODE_ALLIN;
    }
    t
}

/// Hand-level fields backed by HandScratch, with the last required street.
fn numeric_replay_street(field: NumericField) -> Option<u8> {
    use NumericField::*;
    match field {
        StartingEffStackBb | EffStackAtDecisionBb | EffStackVpipedBb | PairwiseEffStackBb
        | EffTotalStreetStackBb | EffTotalStreetVpipedBb | OpenToBb | NLimpers | PreflopRaises
        | NStreetActive | NActiveWithChips => Some(0),
        NFlop | NFlopActive | NbFlop | FlopInitialPotBb => Some(1),
        NTurn | NTurnActive | NbTurn | TurnInitialPotBb => Some(2),
        NRiver | NRiverActive | NbRiver | RiverInitialPotBb => Some(3),
        _ => None,
    }
}

fn scan_arith_max_street(expr: &ArithExpr, max_street: &mut u8) {
    match expr {
        ArithExpr::Field(field) => {
            if let Some(st) = numeric_replay_street(*field) {
                *max_street = (*max_street).max(st);
            }
        }
        ArithExpr::Neg(x) | ArithExpr::Abs(x) => scan_arith_max_street(x, max_street),
        ArithExpr::Add(a, b)
        | ArithExpr::Sub(a, b)
        | ArithExpr::Mul(a, b)
        | ArithExpr::Div(a, b)
        | ArithExpr::Min(a, b)
        | ArithExpr::Max(a, b) => {
            scan_arith_max_street(a, max_street);
            scan_arith_max_street(b, max_street);
        }
        ArithExpr::Const(_) => {}
    }
}

fn scan_pred_replay_opts(pred: &Pred, scope: StatScope, opts: &mut ReplayOpts) {
    match pred {
        Pred::And(items) | Pred::Or(items) => {
            for it in items {
                scan_pred_replay_opts(it, scope, opts);
            }
        }
        Pred::Not(inner) => scan_pred_replay_opts(inner, scope, opts),
        Pred::OpenerPosIn(_) => {
            opts.need_seat_positions = true;
            // A hand-level opener may raise after the subject folds.
            opts.need_after_hero_fold |= scope == StatScope::Hand;
        }
        Pred::AggrPosIn(_)
        | Pred::OppPosIn(_)
        | Pred::IsIpAll
        | Pred::IsOopAll
        | Pred::IsIpVpiped
        | Pred::IsOopVpiped => {
            opts.need_seat_positions = true;
        }
        Pred::ActedFlop | Pred::SawFlop => opts.max_street = opts.max_street.max(1),
        Pred::SawTurn => opts.max_street = opts.max_street.max(2),
        Pred::SawRiver => opts.max_street = 3,
        Pred::HeroStreetLine { street: st, .. } | Pred::FirstBettorRole { street: st, .. } => {
            opts.max_street = opts.max_street.max((*st as u8).min(3));
        }
        Pred::ArithCmp { lhs, rhs, .. } => {
            scan_arith_max_street(lhs, &mut opts.max_street);
            scan_arith_max_street(rhs, &mut opts.max_street);
        }
        Pred::LineMatch(pat) => {
            if pat.cross_street {
                opts.line_mask |= 1u8 << 4;
                opts.max_street = 3;
            } else if let Some(st) = pat.street {
                let s_u8 = (st as u8).min(3);
                opts.line_mask |= 1u8 << s_u8;
                opts.max_street = opts.max_street.max(s_u8);
            } else {
                match scope {
                    StatScope::Preflop => opts.line_mask |= 1u8 << 0,
                    StatScope::Flop => {
                        opts.line_mask |= 1u8 << 1;
                        opts.max_street = opts.max_street.max(1);
                    }
                    StatScope::Turn => {
                        opts.line_mask |= 1u8 << 2;
                        opts.max_street = opts.max_street.max(2);
                    }
                    StatScope::River => {
                        opts.line_mask |= 1u8 << 3;
                        opts.max_street = 3;
                    }
                    StatScope::Postflop => {
                        opts.line_mask |= 0b0000_1110;
                        opts.max_street = 3;
                    }
                    StatScope::Hand | StatScope::AnyDecision => {
                        opts.line_mask |= 0b0000_1111;
                        opts.max_street = 3;
                    }
                }
            }
            for step in &pat.steps {
                if step.position.is_some()
                    || step.position_mask.is_some()
                    || step.is_ip_all
                    || step.is_oop_all
                    || step.is_ip_vpiped
                    || step.is_oop_vpiped
                {
                    opts.need_seat_positions = true;
                }
                if step.needs_numeric_details() {
                    opts.line_mask |= 1u8 << 5;
                }
                if step.action == LineAction::Fold {
                    opts.line_mask |= 1u8 << 6;
                }
            }
        }
        _ => {}
    }
}

pub(crate) const HTAG_ACTED_PRE: u16 = 1 << 0;
pub(crate) const HTAG_ACTED_FLOP: u16 = 1 << 1;
pub(crate) const HTAG_SAW_FLOP: u16 = 1 << 2;
pub(crate) const HTAG_WENT_TO_SD: u16 = 1 << 3;
pub(crate) const HTAG_NOT_WENT_TO_SD: u16 = 1 << 4;
pub(crate) const HTAG_WTSD: u16 = 1 << 5;
pub(crate) const HTAG_NOT_WALK: u16 = 1 << 6;
pub(crate) const HTAG_VPIP: u16 = 1 << 7;
pub(crate) const HTAG_PFR: u16 = 1 << 8;
pub(crate) const HTAG_WON_POS: u16 = 1 << 9;
pub(crate) const HTAG_WON_ANY: u16 = 1 << 10;
pub(crate) const HTAG_NOT_WON_ANY: u16 = 1 << 11;
pub(crate) const HTAG_WON_SD: u16 = 1 << 12;
pub(crate) const HTAG_NOT_WON_SD: u16 = 1 << 13;
pub(crate) const HTAG_NFLOP_2: u16 = 1 << 14;

/// Bitmask of `PlayerHandRec::preflop_flags` that are ONLY set on voluntary Call/Bet/Raise/AllIn
/// preflop decisions (never on Fold), guaranteeing `acted_pre == true` with 100% mathematical certainty.
const PF_ACTED_PRE_VPIP_CERTAIN: u64 = pf_flags::VPIP
    | pf_flags::PFR
    | pf_flags::LIMP
    | pf_flags::RFI
    | pf_flags::THREE_BET
    | pf_flags::FOUR_BET
    | pf_flags::COLD_CALL
    | pf_flags::SQUEEZE
    | pf_flags::CALL_3BET;

/// Bitmask of `PlayerHandRec::preflop_flags` recorded on non-forced preflop decision opportunities.
/// Combined with `!HAD_ALLIN && starting_stack > bb + ante + straddle`, guarantees `own_stack_before > 0`
/// and `!allin[s]`, so `SYNTHESIZED_FOLD` skip in `replay_events_core` cannot fire -> `acted_pre == true`.
const PF_ACTED_PRE_OPP_CERTAIN: u64 = pf_flags::RFI_OPP
    | pf_flags::LIMP_OPP
    | pf_flags::THREE_BET_OPP
    | pf_flags::FOUR_BET_OPP
    | pf_flags::FOLD_TO_3BET
    | pf_flags::FOLD_TO_3BET_OPP;

/// Exact zero-replay check for `acted_pre` / `vpip` / `pfr` / `saw_flop` using ONLY `HandRec` and
/// `PlayerHandRec::preflop_flags`. Returns `Some((acted_pre, vpip, pfr, saw_flop))` ONLY when every
/// bit is 100% mathematically guaranteed identical to `replay_events_core`; returns `None` otherwise
/// so the caller falls back cleanly to `replay_hand_flags_only` / `replay_with_opts`.
#[inline]
pub(crate) fn exact_preflop_flags_without_replay(
    hand: &HandRec,
    player: &PlayerHandRec,
    needs_saw_flop: bool,
    needs_pfr: bool,
) -> Option<(bool, bool, bool, bool)> {
    // `replay_events_core` skips seat_idx >= 16 completely (`acted_pre = vpip = pfr = false`).
    if player.seat_idx >= 16 {
        return None;
    }
    let pf = player.preflop_flags;
    let saw_flop = if (pf & pf_flags::SAW_FLOP) != 0 {
        true
    } else if !needs_saw_flop || hand.board_lens[0] < 3 {
        false
    } else {
        // Board has >=3 cards and SAW_FLOP is unset: could be a preflop all-in runout where
        // `replay_events_core` sets `saw_flop = true` for non-folded seats. Fall back to replay.
        return None;
    };
    if hand.event_count == 0 {
        return Some((false, false, false, saw_flop));
    }
    let vpip = (pf & pf_flags::VPIP) != 0;
    let pfr = (pf & pf_flags::PFR) != 0;
    // A non-raising preflop `ActionKind::Raise` (`new_street_bet <= current_bet`) leaves `pf_flags::PFR`
    // unset in canonicalization while `replay_events_core` sets `scratch.pfr = true`. Fall back to
    // event replay whenever a batch queries `PFR` and `vpip && !pfr`!
    if needs_pfr && vpip && !pfr {
        return None;
    }
    if (pf & PF_ACTED_PRE_VPIP_CERTAIN) != 0 {
        return Some((true, vpip, pfr, saw_flop));
    }
    if (pf & pf_flags::BB_WALK) != 0 {
        return Some((false, false, false, saw_flop));
    }
    if (pf & PF_ACTED_PRE_OPP_CERTAIN) != 0
        && (pf & pf_flags::HAD_ALLIN) == 0
        && (pf & pf_flags::DEAD_SB_HAND) == 0
        && player.starting_stack
            > hand
                .bb_units
                .saturating_mul(3)
                .saturating_add(hand.ante_units.saturating_mul(2))
                .saturating_add(hand.straddle_units.saturating_mul(2))
                .max(0)
    {
        return Some((true, vpip, pfr, saw_flop));
    }
    None
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct HotHandSlot {
    pub(crate) slot: usize,
    pub(crate) req_opp_tags: u16,
    pub(crate) req_act_tags: u16,
    pub(crate) flags: u8, // bit 0: exact_opp, bit 1: exact_act, bit 2: has_filter, bit 3: is_mean
}

fn extract_hand_guard(pred: &Pred) -> (u16, bool) {
    match pred {
        Pred::True => (0, true),
        Pred::And(items) => {
            let mut tags = 0u16;
            let mut exact = true;
            for it in items {
                let (t, ex) = extract_hand_guard(it);
                tags |= t;
                if !ex {
                    exact = false;
                }
            }
            (tags, exact)
        }
        Pred::ActedPre => (HTAG_ACTED_PRE, true),
        Pred::ActedFlop => (HTAG_ACTED_FLOP, true),
        Pred::SawFlop => (HTAG_SAW_FLOP, true),
        Pred::WentToSd => (HTAG_WENT_TO_SD, true),
        Pred::Wtsd => (HTAG_WTSD, true),
        Pred::Vpip => (HTAG_VPIP, true),
        Pred::Pfr => (HTAG_PFR, true),
        Pred::WonNetPositive => (HTAG_WON_POS, true),
        Pred::WonAnyPot => (HTAG_WON_ANY, true),
        Pred::WonAtSd => (HTAG_WON_SD, true),
        Pred::Not(inner) => match inner.as_ref() {
            Pred::Walk => (HTAG_NOT_WALK, true),
            Pred::WentToSd => (HTAG_NOT_WENT_TO_SD, true),
            Pred::WonAnyPot => (HTAG_NOT_WON_ANY, true),
            Pred::WonAtSd => (HTAG_NOT_WON_SD, true),
            _ => (0, false),
        },
        Pred::ArithCmp {
            lhs: ArithExpr::Field(NumericField::NFlop),
            op: CmpOp::Eq,
            rhs: ArithExpr::Const(v),
        } if *v == 2.0 => (HTAG_NFLOP_2, true),
        _ => (0, false),
    }
}

#[inline]
pub(crate) fn compute_hand_tags(player: &PlayerHandRec, scratch: &HandScratch) -> u16 {
    let mut t = 0u16;
    if scratch.acted_pre {
        t |= HTAG_ACTED_PRE;
    }
    if scratch.acted_flop {
        t |= HTAG_ACTED_FLOP;
    }
    if scratch.saw_flop {
        t |= HTAG_SAW_FLOP;
    }
    if scratch.went_to_sd {
        t |= HTAG_WENT_TO_SD;
        if scratch.saw_flop {
            t |= HTAG_WTSD;
        }
    } else {
        t |= HTAG_NOT_WENT_TO_SD;
    }
    if !scratch.is_walk {
        t |= HTAG_NOT_WALK;
    }
    if scratch.vpip {
        t |= HTAG_VPIP;
    }
    if scratch.pfr {
        t |= HTAG_PFR;
    }
    if player.net_units > 0 {
        t |= HTAG_WON_POS;
    }
    if (player.preflop_flags & pf_flags::WON_ANY_POT) != 0 {
        t |= HTAG_WON_ANY;
    } else {
        t |= HTAG_NOT_WON_ANY;
    }
    if (player.preflop_flags & pf_flags::WON_AT_SD) != 0 {
        t |= HTAG_WON_SD;
    } else {
        t |= HTAG_NOT_WON_SD;
    }
    if scratch.n_street_start[1] == 2 {
        t |= HTAG_NFLOP_2;
    }
    t
}

fn pred_needs_after_hero_fold(pred: &Pred) -> bool {
    match pred {
        Pred::And(items) | Pred::Or(items) => items.iter().any(pred_needs_after_hero_fold),
        Pred::Not(inner) => pred_needs_after_hero_fold(inner),
        Pred::ArithCmp { lhs, rhs, .. } => {
            arith_needs_after_hero_fold(lhs) || arith_needs_after_hero_fold(rhs)
        }
        Pred::LineMatch(_)
        | Pred::PotTypeIs(_)
        | Pred::OpenFirstIn
        | Pred::FirstBettorRole { .. }
        | Pred::IsPfa
        | Pred::PfaIn
        | Pred::PfaBefore
        | Pred::PfaAllIn => true,
        _ => false,
    }
}

fn arith_needs_after_hero_fold(expr: &ArithExpr) -> bool {
    match expr {
        ArithExpr::Field(f) => matches!(
            f,
            NumericField::StartingEffStackBb
                | NumericField::NFlop
                | NumericField::NFlopActive
                | NumericField::NTurn
                | NumericField::NTurnActive
                | NumericField::NRiver
                | NumericField::NRiverActive
                | NumericField::NbFlop
                | NumericField::NbTurn
                | NumericField::NbRiver
                | NumericField::FlopInitialPotBb
                | NumericField::TurnInitialPotBb
                | NumericField::RiverInitialPotBb
                | NumericField::PreflopRaises
                | NumericField::NLimpers
                | NumericField::OpenToBb
        ),
        ArithExpr::Neg(x) | ArithExpr::Abs(x) => arith_needs_after_hero_fold(x),
        ArithExpr::Add(a, b)
        | ArithExpr::Sub(a, b)
        | ArithExpr::Mul(a, b)
        | ArithExpr::Div(a, b)
        | ArithExpr::Min(a, b)
        | ArithExpr::Max(a, b) => {
            arith_needs_after_hero_fold(a) || arith_needs_after_hero_fold(b)
        }
        ArithExpr::Const(_) => false,
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum SidecarExecMode {
    /// Exact Hand-scope tag-only batch (`HANDS`, `VPIP`, `PFR`, `WTSD`, `WWSF`, `WSD`, `BB/100`, `EV BB/100`):
    /// reads ONLY `seats_hot` + `seats_fin` (+ `seats_ev` from `decisions_ev.bin` v2 when `A::NEEDS_EXTENDED` or `StartingEffStack` filter).
    HandTagsOnly,
    /// Exact Hand + Decision tags-only batch (no LineMatch, no NumericBand/FastMulCmp, no decision-stack filter):
    /// reads `decisions_hot.bin` (+ `decisions_ev.bin` v2 when `A::NEEDS_EV || A::NEEDS_EXTENDED`).
    HotDecisionsOnly,
    /// Exact Hand + Decision tags + supported numeric bands / FastMulCmp / decision stack filters via `decisions_num.bin`.
    HotDecisionsPlusNumeric,
    /// Exact Lean `HandScratch` reconstruction from `decisions_hot.bin` + `decisions_ev.bin` v2 + `decisions_lines.bin` v1:
    /// supports `LineMatch` (non-sizing), `HeroStreetLine`, `FirstBettorRole`, `Pred::Or`, `IsCash`/`IsTournament`/`IsPko`,
    /// `VpipH2n`, `H2nFlop/Turn/RiverBoardMask`, `OpenerPosIn`/`AggrPosIn`/`OppPosIn`, `SizeToPotBp` (0-ULP),
    /// `ToCallBb` vs `0.0`, `Mean`, `per_stat_filter` (without hole cards / decision-stack filters).
    ReconstructFromLines,
    /// Exact Full `HandScratch` reconstruction from `decisions_hot.bin` + `decisions_ev.bin` v2 + `decisions_lines.bin` v1 + `decisions_num.bin` v2:
    /// supports ALL non-hole-card / non-token-sizing predicates, ALL H2N3 numeric fields, AND decision stack filters.
    ReconstructFromLinesPlusNum,
    /// Requires full event replay (hole-card predicates, token-sizing `LineStep`s, overlays, `TimeMs`/`BountyUnits`).
    FullReplay,
}

impl SidecarExecMode {
    #[inline]
    pub(crate) fn merge(self, other: Self) -> Self {
        use SidecarExecMode::*;
        match (self, other) {
            (FullReplay, _) | (_, FullReplay) => FullReplay,
            (ReconstructFromLinesPlusNum, _) | (_, ReconstructFromLinesPlusNum) => {
                ReconstructFromLinesPlusNum
            }
            (ReconstructFromLines, HotDecisionsPlusNumeric)
            | (HotDecisionsPlusNumeric, ReconstructFromLines) => ReconstructFromLinesPlusNum,
            (ReconstructFromLines, _) | (_, ReconstructFromLines) => ReconstructFromLines,
            (HotDecisionsPlusNumeric, _) | (_, HotDecisionsPlusNumeric) => HotDecisionsPlusNumeric,
            (HotDecisionsOnly, _) | (_, HotDecisionsOnly) => HotDecisionsOnly,
            (HandTagsOnly, HandTagsOnly) => HandTagsOnly,
        }
    }

    #[inline]
    pub(crate) fn is_reconstruct(self) -> bool {
        matches!(
            self,
            Self::ReconstructFromLines | Self::ReconstructFromLinesPlusNum
        )
    }
}

#[inline]
pub(crate) fn filter_needs_dec_num_stacks(filter: &CompiledFilter) -> bool {
    filter.all_stack_filters.iter().any(|sf| {
        !matches!(
            sf.basis,
            StackBasis::StartingOwnStack | StackBasis::StartingEffStack
        )
    })
}

#[inline]
pub(crate) fn field_supported_by_dec_num_sidecar(field: NumericField) -> bool {
    matches!(
        field,
        NumericField::NPlayers
            | NumericField::TableMax
            | NumericField::StartingStackBb
            | NumericField::StartingEffStackBb
            | NumericField::OwnStackBb
            | NumericField::EffStackAtDecisionBb
            | NumericField::EffStackVpipedBb
            | NumericField::PairwiseEffStackBb
            | NumericField::OwnTotalStreetStackBb
            | NumericField::EffTotalStreetStackBb
            | NumericField::EffTotalStreetVpipedBb
            | NumericField::PotBeforeBb
            | NumericField::StreetInitialPotBb
            | NumericField::Spr
            | NumericField::StreetInitialSpr
            | NumericField::ToCallBb
            | NumericField::CallAmountBb
            | NumericField::FacingBetBb
            | NumericField::AmountBb
            | NumericField::EffectiveAmountBb
            | NumericField::SizeToPotBp
            | NumericField::SizeToInitialPotBp
            | NumericField::CallSizeToPotBp
            | NumericField::CallSizeToInitialPotBp
            | NumericField::AggrSizeToPotBp
            | NumericField::NStreet
            | NumericField::NFlop
            | NumericField::NBets
            | NumericField::NCallers
            | NumericField::NChecked
            | NumericField::ActionNumOnStreet
            | NumericField::NShortAllins
            | NumericField::HeroPreflopRaiseLevel
    )
}

#[inline]
pub(crate) fn field_supported_by_reconstruct_lines(field: NumericField) -> bool {
    matches!(
        field,
        NumericField::OneBb
            | NumericField::BbUnits
            | NumericField::SbBb
            | NumericField::AnteBb
            | NumericField::StraddleBb
            | NumericField::NPlayers
            | NumericField::TableMax
            | NumericField::BuyinCents
            | NumericField::StartingStackBb
            | NumericField::StartingEffStackBb
            | NumericField::NetBb
            | NumericField::EvNetBb
            | NumericField::EvFromNodeBb
            | NumericField::NetCurrency
            | NumericField::EvNetCurrency
            | NumericField::ActionNumOnStreet
            | NumericField::NBets
            | NumericField::NCallers
            | NumericField::NChecked
            | NumericField::NShortAllins
            | NumericField::NLimpers
            | NumericField::PreflopRaises
            | NumericField::HeroPreflopRaiseLevel
            | NumericField::NStreet
            | NumericField::NStreetActive
            | NumericField::NActiveWithChips
            | NumericField::NLeft
            | NumericField::NFlop
            | NumericField::NFlopActive
            | NumericField::NTurn
            | NumericField::NTurnActive
            | NumericField::NRiver
            | NumericField::NRiverActive
            | NumericField::NbFlop
            | NumericField::NbTurn
            | NumericField::NbRiver
            | NumericField::StreetIdx
            | NumericField::SizeToPotBp
    )
}

#[inline]
pub(crate) fn field_supported_by_reconstruct_plus_num(field: NumericField) -> bool {
    field_supported_by_reconstruct_lines(field)
        || field_supported_by_dec_num_sidecar(field)
        || matches!(
            field,
            NumericField::FlopInitialPotBb
                | NumericField::TurnInitialPotBb
                | NumericField::RiverInitialPotBb
                | NumericField::TotalStreetBetBb
                | NumericField::EffectiveTotalStreetBetBb
                | NumericField::PrevBetIncrementBb
                | NumericField::OpenToBb
                | NumericField::MinRaiseToBb
                | NumericField::MinRaiseAddBb
                | NumericField::SizeToPotPct
                | NumericField::SizeToPrevActionBp
                | NumericField::SizePlPotPctBp
                | NumericField::RaiseMultipleX
                | NumericField::FacingSizeToPotBp
                | NumericField::FacingSizeToInitialPotBp
                | NumericField::FacingSizeToPrevActionBp
                | NumericField::FacingEffectiveBetBb
                | NumericField::RemainingAfterActionBb
                | NumericField::HeroInvestedBeforeBb
        )
}

fn arith_fields_ok(expr: &ArithExpr, allow_num: bool) -> bool {
    match expr {
        ArithExpr::Const(_) => true,
        ArithExpr::Field(f) => {
            if allow_num {
                field_supported_by_reconstruct_plus_num(*f)
            } else {
                field_supported_by_reconstruct_lines(*f)
            }
        }
        ArithExpr::Neg(a) | ArithExpr::Abs(a) => arith_fields_ok(a, allow_num),
        ArithExpr::Add(a, b)
        | ArithExpr::Sub(a, b)
        | ArithExpr::Mul(a, b)
        | ArithExpr::Div(a, b)
        | ArithExpr::Min(a, b)
        | ArithExpr::Max(a, b) => arith_fields_ok(a, allow_num) && arith_fields_ok(b, allow_num),
    }
}

fn pred_ok_for_reconstruct(pred: &Pred, allow_num: bool) -> bool {
    match pred {
        Pred::True | Pred::False => true,
        Pred::And(items) | Pred::Or(items) => {
            items.iter().all(|p| pred_ok_for_reconstruct(p, allow_num))
        }
        Pred::Not(inner) => pred_ok_for_reconstruct(inner, allow_num),
        Pred::ArithCmp { lhs, op: _, rhs } => {
            if !allow_num
                && matches!(
                    (lhs, rhs),
                    (ArithExpr::Field(NumericField::ToCallBb), ArithExpr::Const(v))
                        | (ArithExpr::Const(v), ArithExpr::Field(NumericField::ToCallBb))
                        if *v == 0.0
                )
            {
                return true;
            }
            arith_fields_ok(lhs, allow_num) && arith_fields_ok(rhs, allow_num)
        }
        Pred::LineMatch(pat) => !pat.steps.iter().any(LineStep::needs_numeric_details),
        Pred::PostflopCategoryIn(_)
        | Pred::HandClassIn(_)
        | Pred::Combo169In(_)
        | Pred::HasFlushDraw
        | Pred::HasOesd
        | Pred::HasGutshot
        | Pred::H2nHandMask { .. } => false,
        Pred::ActionIs(_)
        | Pred::StreetIs(_)
        | Pred::IsStrictAllIn
        | Pred::IsH2nAllIn
        | Pred::IsEffectiveAllIn
        | Pred::IsModeAllIn
        | Pred::IsFullRaise
        | Pred::IsIncompleteAllIn
        | Pred::RaiseAvail
        | Pred::NaiRaiseAvail
        | Pred::FullRaiseAvail
        | Pred::CallIsAllIn
        | Pred::FacingAllIn
        | Pred::FacingShortAllIn
        | Pred::HeroPosIn(_)
        | Pred::OpenerPosIn(_)
        | Pred::AggrPosIn(_)
        | Pred::OppPosIn(_)
        | Pred::IsIpAll
        | Pred::IsOopAll
        | Pred::IsIpVpiped
        | Pred::IsOopVpiped
        | Pred::IsRelMid
        | Pred::IsHuStreet
        | Pred::IsHuActive
        | Pred::IsHuTable
        | Pred::IsSbOnBtn
        | Pred::IsHeroByNickname
        | Pred::Walk
        | Pred::ActedPre
        | Pred::Vpip
        | Pred::Pfr
        | Pred::VpipH2n
        | Pred::SawFlop
        | Pred::ActedFlop
        | Pred::SawTurn
        | Pred::SawRiver
        | Pred::WentToSd
        | Pred::Wtsd
        | Pred::WonAnyPot
        | Pred::WonAtSd
        | Pred::LostAtSd
        | Pred::WonNetPositive
        | Pred::AllInHand
        | Pred::HasHoleCards
        | Pred::IsCash
        | Pred::IsTournament
        | Pred::IsPko
        | Pred::Unopened
        | Pred::OpenFirstIn
        | Pred::PotTypeIs(_)
        | Pred::IsPfa
        | Pred::PfaIn
        | Pred::PfaBefore
        | Pred::PfaAllIn
        | Pred::AggrIsPfa
        | Pred::AggrIsAllIn
        | Pred::HeroActedBeforeOnStreet
        | Pred::HeroLastActionOnStreet
        | Pred::LastNonFoldActionOnStreet
        | Pred::NoRaiseBeforeOnStreet
        | Pred::IsFirstRaiseOnStreet
        | Pred::HeroPrevOnStreet(_)
        | Pred::HeroStreetLine { .. }
        | Pred::FirstBettorRole { .. }
        | Pred::BoardTextureAll(_)
        | Pred::BoardTextureAny(_)
        | Pred::BoardTextureNone(_)
        | Pred::H2nFlopBoardMask(_)
        | Pred::H2nTurnBoardMask(_)
        | Pred::H2nRiverBoardMask(_) => true,
    }
}

pub(crate) struct CompiledPlainStat {
    pub def: PlainStatDef,
    pub opp: CompiledPred,
    pub act: CompiledPred,
    pub per_stat_filter: Option<CompiledFilter>,
}

/// Reusable per-worker evaluation state for `CompiledBatch::eval_replayed_hand_into_fast`.
pub(crate) struct EvalState {
    pub fired: Vec<u32>,
    pub line_cache: Vec<u32>,
    pub curr_line_cache: Vec<u32>,
    pub group_fired_opp: Vec<u32>,
    pub group_fired_act: Vec<u32>,
    pub group_opps: Vec<u64>,
    pub epoch: u32,
    pub dec_epoch: u32,
}

thread_local! {
    static LEGACY_EVAL_STATE: std::cell::RefCell<EvalState> =
        std::cell::RefCell::new(EvalState::empty());
}

impl EvalState {
    pub fn empty() -> Self {
        Self {
            fired: Vec::new(),
            line_cache: Vec::new(),
            curr_line_cache: Vec::new(),
            group_fired_opp: Vec::new(),
            group_fired_act: Vec::new(),
            group_opps: Vec::new(),
            epoch: 0,
            dec_epoch: 0,
        }
    }

    pub fn new(batch: &CompiledBatch) -> Self {
        let n_groups = batch.opp_group_spans.len();
        Self {
            fired: vec![0u32; batch.stats.len()],
            line_cache: vec![0u32; batch.cached_lines.len()],
            curr_line_cache: vec![0u32; batch.cached_curr_lines.len()],
            group_fired_opp: vec![0u32; n_groups],
            group_fired_act: vec![0u32; n_groups],
            group_opps: vec![0u64; n_groups],
            epoch: 0,
            dec_epoch: 0,
        }
    }

    /// Resize internal scratch vectors to fit `batch` with zero allocations once warmed.
    #[inline]
    pub fn ensure_for(&mut self, batch: &CompiledBatch) {
        let n_stats = batch.stats.len();
        if self.fired.len() < n_stats {
            self.fired.resize(n_stats, 0);
        }
        let n_lines = batch.cached_lines.len();
        if self.line_cache.len() < n_lines {
            self.line_cache.resize(n_lines, 0);
        }
        let n_curr = batch.cached_curr_lines.len();
        if self.curr_line_cache.len() < n_curr {
            self.curr_line_cache.resize(n_curr, 0);
        }
        let n_groups = batch.opp_group_spans.len();
        if self.group_fired_opp.len() < n_groups {
            self.group_fired_opp.resize(n_groups, 0);
            self.group_fired_act.resize(n_groups, 0);
            self.group_opps.resize(n_groups, 0);
        }
    }

    #[inline]
    pub fn next_hand_epoch(&mut self) -> u32 {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch >= 0x3FFF_FFFF {
            self.fired.fill(0);
            self.line_cache.fill(0);
            self.group_fired_opp.fill(0);
            self.epoch = 1;
        }
        self.epoch
    }

    #[inline]
    pub fn next_dec_epoch(&mut self) -> u32 {
        self.dec_epoch = self.dec_epoch.wrapping_add(1);
        if self.dec_epoch >= 0x3FFF_FFFF {
            self.curr_line_cache.fill(0);
            self.dec_epoch = 1;
        }
        self.dec_epoch
    }

    /// Flushes accumulated `group_opps` into `accs[slot].opps` and resets `group_opps` to 0.
    pub(crate) fn flush_group_opps_into<A: StatAccSink>(
        &mut self,
        batch: &CompiledBatch,
        accs: &mut [A],
    ) {
        for (gid, count) in self.group_opps.iter_mut().enumerate() {
            let c = *count;
            if c != 0 {
                *count = 0;
                let (start, len) = batch.opp_group_spans[gid];
                let s = start as usize;
                for m in &batch.group_members_arena[s..s + len as usize] {
                    accs[m.slot].add_opps(c);
                }
            }
        }
    }
}

pub(crate) struct CompiledBatch {
    pub stats: Vec<CompiledPlainStat>,
    pub(crate) hand_hot: Vec<HotHandSlot>,
    /// 3D direct-dispatch decision table indexed by `[street 0..4][facing_bet 0..2][hero_pos 0..16]`.
    pub(crate) street_pos_hot: [[[DecisionBucket; 16]; 2]; 4],
    /// Flat contiguous arena storing all `OppGroupMember`s (eliminates per-group `Vec` indirection).
    pub(crate) group_members_arena: Vec<OppGroupMember>,
    /// Global `opp_group_id -> (members_start, members_len)` into `group_members_arena`.
    pub opp_group_spans: Vec<(u32, u8)>,
    /// Deduplicated completed prior-street `LinePattern`s evaluated at most ONCE per hand across all stats.
    pub cached_lines: Vec<LinePattern>,
    /// Deduplicated current-street `LinePattern`s evaluated at most ONCE per decision across all stats.
    pub cached_curr_lines: Vec<LinePattern>,
    pub needs_replay: bool,
    pub needs_hole_cards: bool,
    pub any_per_stat_dec_stack_filter: bool,
    /// True when the batch contains ONLY exact `Hand`-scope flag stats (`VPIP`, `PFR`, `WTSD`, `WWSF`, `WSD`, `HANDS`)
    /// eligible for `MultiSeatScratch::replay_hand_flags_only`.
    pub simple_hand_flags_only: bool,
    /// True when `simple_hand_flags_only` AND no hand stat requires `HTAG_ACTED_FLOP` or `HTAG_NFLOP_2`
    /// (enables exact per-hand zero-replay fast-path via `exact_preflop_flags_without_replay`).
    pub only_acted_pre_vpip_pfr: bool,
    /// True when `only_acted_pre_vpip_pfr` AND some stat checks `HTAG_SAW_FLOP` / `HTAG_WTSD`.
    pub acted_pre_needs_saw_flop: bool,
    /// True when `only_acted_pre_vpip_pfr` AND some stat checks `HTAG_PFR`.
    pub acted_pre_needs_pfr: bool,
    /// Sidecar compatibility flags computed at compile time.
    pub sidecar_all_hand_exact: bool,
    pub sidecar_all_dec_tag_exact: bool,
    pub sidecar_all_dec_num_supported: bool,
    pub sidecar_reconstruct_lines_ok: bool,
    pub sidecar_reconstruct_plus_num_ok: bool,
    pub any_per_stat_num_stack_filter: bool,
    pub uses_hero_street_line: bool,
    pub has_any_dec_stat: bool,
    #[allow(dead_code)]
    pub min_max_street: u8,
    /// Bitwise intersection of `PlayerHandRec::preflop_flags` required by ALL replay-needing stats.
    pub replay_req_pf_flags: u64,
    /// Minimum primary board card count (`0 / 3 / 4 / 5`) required by ALL replay-needing stats.
    pub replay_min_board_len: u8,
    /// Union of positions that can reach a decision slot. A hand predicate that needs events disables this guard.
    pub(crate) replay_pos_mask: u16,
    pub replay_opts: ReplayOpts,
    pub first_req_dec_tags: u128,
    pub first_req_pos_mask: u16,
}

fn has_empty_hero_pos_intersection(pred: &Pred) -> bool {
    let mut acc: Option<u16> = None;
    let mut saw_straddle = false;
    let mut visit = |m: u16| {
        if (m & STRADDLE_POS_BIT) != 0 {
            saw_straddle = true;
        }
        acc = Some(match acc {
            None => m,
            Some(prev) => prev & m,
        });
    };
    match pred {
        Pred::HeroPosIn(m) => visit(*m),
        Pred::And(items) => {
            for it in items {
                if let Pred::HeroPosIn(m) = it {
                    visit(*m);
                }
            }
        }
        _ => {}
    }
    !saw_straddle && acc == Some(0)
}

impl CompiledBatch {
    pub fn compile(defs: &[PlainStatDef]) -> Self {
        Self::compile_with_options(defs, 0, false)
    }

    pub fn compile_with_min_street(defs: &[PlainStatDef], min_max_street: u8) -> Self {
        Self::compile_with_options(defs, min_max_street, defs.len() >= 2)
    }

    pub fn compile_with_options(
        defs: &[PlainStatDef],
        min_max_street: u8,
        enable_line_cache: bool,
    ) -> Self {
        let mut stats = Vec::with_capacity(defs.len());
        let mut hand_hot = Vec::new();
        let mut bucket_groups: [[[Vec<(Option<NumericBand>, usize)>; 16]; 2]; 4] =
            std::array::from_fn(|_| std::array::from_fn(|_| std::array::from_fn(|_| Vec::new())));
        let mut bucket_fallback: [[[Vec<(Option<NumericBand>, HotDecisionSlot)>; 16]; 2]; 4] =
            std::array::from_fn(|_| std::array::from_fn(|_| std::array::from_fn(|_| Vec::new())));

        struct TempOppGroup {
            req_dec_tags: u128,
            is_single_street: bool,
            req_line_id: u16,
            req_curr_line_id: u16,
            min_nonfold_toks: u8,
            max_nonfold_toks: u8,
            fast_cmp: Option<FastMulCmp>,
            act_to_member_mask: [u32; 5],
            members: Vec<OppGroupMember>,
        }
        let mut temp_groups: Vec<TempOppGroup> = Vec::new();
        let mut global_group_key_map: HashMap<GlobalOppKey, Vec<usize>> = HashMap::new();
        let mut group_placements: Vec<(u8, StatScope, u128, Option<NumericBand>)> = Vec::new();

        let mut cached_lines: Vec<LinePattern> = Vec::new();
        let mut cached_curr_lines: Vec<LinePattern> = Vec::new();
        let mut needs_replay = false;
        let mut needs_hole_cards = false;
        let mut any_per_stat_dec_stack_filter = false;
        let mut has_hand_replay = false;
        let mut has_any_dec_stat = false;
        let mut all_hand_exact_flags = min_max_street == 0 && !defs.is_empty();
        let mut only_acted_pre_vpip_pfr = min_max_street == 0 && !defs.is_empty();
        let mut acted_pre_needs_saw_flop = false;
        let mut acted_pre_needs_pfr = false;
        let mut sidecar_all_hand_exact = true;
        let mut sidecar_all_dec_tag_exact = true;
        let mut sidecar_all_dec_num_supported = true;
        let mut sidecar_reconstruct_lines_ok = true;
        let mut sidecar_reconstruct_plus_num_ok = true;
        let mut any_per_stat_num_stack_filter = false;
        let mut uses_hero_street_line = false;

        let mut dec_pf_intersection: u64 = u64::MAX;
        let mut min_board_intersection: u8 = u8::MAX;
        let mut replay_pos_mask = 0u16;
        let mut replay_opts = ReplayOpts {
            line_mask: 0,
            need_seat_positions: false,
            need_after_hero_fold: min_max_street > 0,
            max_street: min_max_street.min(3),
        };
        let mut first_req_dec_tags = 0u128;
        let mut first_req_pos_mask = 0u16;

        for (slot, def) in defs.iter().enumerate() {
            let prior_cap = if enable_line_cache {
                scope_max_prior_street(def.scope)
            } else {
                None
            };
            let opp = CompiledPred::compile_with_line_pool(
                &def.opp,
                prior_cap,
                if enable_line_cache {
                    Some(&mut cached_lines)
                } else {
                    None
                },
            );
            let act = CompiledPred::compile_with_line_pool(
                &def.act,
                prior_cap,
                if enable_line_cache {
                    Some(&mut cached_lines)
                } else {
                    None
                },
            );
            let per_stat_filter = def
                .filter
                .as_ref()
                .map(|f| f.compile(&Subject::AllPlayers));

            if opp.uses_hole_cards()
                || act.uses_hole_cards()
                || per_stat_filter
                    .as_ref()
                    .is_some_and(|f| f.only_with_hole_cards)
                || matches!(
                    def.value_mode,
                    StatValueMode::Mean {
                        field: NumericField::HandClassCode
                            | NumericField::PostflopCategoryCode
                            | NumericField::Combo169,
                        ..
                    }
                )
            {
                needs_hole_cards = true;
            }
            if opp.ops.iter().any(|op| {
                matches!(op, PredOp::HeroStreetLine(_, _) | PredOp::VpipH2n)
            }) || act.ops.iter().any(|op| {
                matches!(op, PredOp::HeroStreetLine(_, _) | PredOp::VpipH2n)
            }) {
                uses_hero_street_line = true;
            }
            let per_stat_dec_stack = per_stat_filter
                .as_ref()
                .is_some_and(CompiledFilter::has_decision_stack_filter);
            if per_stat_filter
                .as_ref()
                .is_some_and(filter_needs_dec_num_stacks)
            {
                any_per_stat_num_stack_filter = true;
            }
            if per_stat_dec_stack {
                any_per_stat_dec_stack_filter = true;
                replay_opts.max_street = 3;
                replay_opts.need_after_hero_fold |= per_stat_filter
                    .as_ref()
                    .is_some_and(CompiledFilter::needs_starting_eff_stack);
            }

            if sidecar_reconstruct_lines_ok {
                let mean_ok = match def.value_mode {
                    StatValueMode::Mean { field, .. } => {
                        field_supported_by_reconstruct_lines(field)
                    }
                    _ => true,
                };
                if !mean_ok
                    || !pred_ok_for_reconstruct(&def.opp, false)
                    || !pred_ok_for_reconstruct(&def.act, false)
                {
                    sidecar_reconstruct_lines_ok = false;
                }
            }
            if sidecar_reconstruct_plus_num_ok {
                let mean_ok = match def.value_mode {
                    StatValueMode::Mean { field, .. } => {
                        field_supported_by_reconstruct_plus_num(field)
                    }
                    _ => true,
                };
                if !mean_ok
                    || !pred_ok_for_reconstruct(&def.opp, true)
                    || !pred_ok_for_reconstruct(&def.act, true)
                {
                    sidecar_reconstruct_plus_num_ok = false;
                }
            }

            scan_pred_replay_opts(&def.opp, def.scope, &mut replay_opts);
            scan_pred_replay_opts(&def.act, def.scope, &mut replay_opts);
            if pred_needs_after_hero_fold(&def.opp) || pred_needs_after_hero_fold(&def.act) {
                replay_opts.need_after_hero_fold = true;
            }
            let mean_street = if let StatValueMode::Mean { field, .. } = def.value_mode {
                let street = numeric_replay_street(field);
                replay_opts.max_street = replay_opts.max_street.max(street.unwrap_or(0));
                replay_opts.need_after_hero_fold |=
                    arith_needs_after_hero_fold(&ArithExpr::Field(field));
                street
            } else {
                None
            };

            let (req_dec_tags, req_pos_mask, raw_exact_opp) = if def.scope == StatScope::Hand {
                (0u128, 0u16, false)
            } else {
                extract_dec_guard(&def.opp)
            };
            let empty_pos_intersection =
                def.scope != StatScope::Hand && has_empty_hero_pos_intersection(&def.opp);
            if def.scope != StatScope::Hand {
                if req_pos_mask == 0 {
                    if !empty_pos_intersection {
                        replay_pos_mask = u16::MAX;
                    }
                } else {
                    replay_pos_mask |= req_pos_mask;
                }
            }
            if slot == 0 {
                first_req_dec_tags = req_dec_tags;
                first_req_pos_mask = req_pos_mask;
            }

            let req_line_id = if let Some(cap) = prior_cap {
                extract_req_prior_line(&def.opp, cap, &mut cached_lines)
                    .map(|(_, id)| id)
                    .unwrap_or(u16::MAX)
            } else {
                u16::MAX
            };
            let single_scope_street = match def.scope {
                StatScope::Preflop => Some(Street::Preflop),
                StatScope::Flop => Some(Street::Flop),
                StatScope::Turn => Some(Street::Turn),
                StatScope::River => Some(Street::River),
                _ => None,
            };
            let req_curr_line_id = if enable_line_cache {
                single_scope_street
                    .and_then(|st| extract_req_curr_line(&def.opp, st, &mut cached_curr_lines))
                    .unwrap_or(u16::MAX)
            } else {
                u16::MAX
            };

            let opp_band = if def.scope == StatScope::Hand {
                None
            } else {
                NumericBand::from_pred(&def.opp)
            };
            let fast_cmp = if def.scope == StatScope::Hand {
                None
            } else {
                extract_first_fast_mul_cmp(&def.opp)
            };
            let pos_mask_valid = !empty_pos_intersection;
            let exact_opp = if def.scope == StatScope::Hand {
                false
            } else if raw_exact_opp {
                true
            } else {
                let prior_pat = (req_line_id != u16::MAX)
                    .then(|| &cached_lines[req_line_id as usize]);
                let curr_pat = (req_curr_line_id != u16::MAX)
                    .then(|| &cached_curr_lines[req_curr_line_id as usize]);
                opp_is_exact_with_guards(
                    &def.opp,
                    single_scope_street,
                    opp_band,
                    fast_cmp,
                    prior_pat,
                    curr_pat,
                    pos_mask_valid,
                )
            };

            let (req_act_mask, req_act_tags, act_band, exact_act) = match def.value_mode {
                StatValueMode::Frequency | StatValueMode::Count if def.scope != StatScope::Hand => {
                    extract_act_guard(&def.act)
                }
                _ => (0u8, 0u128, None, false),
            };

            let mut hflags = 0u8;
            if exact_opp {
                hflags |= HOT_EXACT_OPP;
            }
            if def.every_decision {
                hflags |= HOT_EVERY;
            }
            if per_stat_filter.is_some() {
                hflags |= HOT_HAS_FILTER;
            }
            if matches!(def.value_mode, StatValueMode::Mean { .. }) {
                hflags |= HOT_IS_MEAN;
            }
            if exact_act {
                hflags |= HOT_EXACT_ACT;
            }

            let mut st_pf = 0u64;
            let mut st_board = 0u8;
            if def.scope == StatScope::Hand {
                let (h_opp_tags, h_opp_exact) = extract_hand_guard(&def.opp);
                let (h_act_tags, h_act_exact) = match def.value_mode {
                    StatValueMode::Frequency | StatValueMode::Count => extract_hand_guard(&def.act),
                    StatValueMode::Mean { .. } => (0, false),
                };
                let is_mean = matches!(def.value_mode, StatValueMode::Mean { .. });
                let mean_is_net_bb = matches!(
                    def.value_mode,
                    StatValueMode::Mean {
                        field: NumericField::NetBb,
                        ..
                    }
                );
                let mean_is_ev_net_bb = matches!(
                    def.value_mode,
                    StatValueMode::Mean {
                        field: NumericField::EvNetBb,
                        ..
                    }
                );
                let mut hhflags = 0u8;
                if h_opp_exact {
                    hhflags |= 1 << 0;
                }
                if h_act_exact {
                    hhflags |= 1 << 1;
                }
                if per_stat_filter.is_some() {
                    hhflags |= 1 << 2;
                }
                if is_mean {
                    hhflags |= 1 << 3;
                }
                if mean_is_net_bb {
                    hhflags |= 1 << 4;
                }
                if mean_is_ev_net_bb {
                    hhflags |= 1 << 5;
                }
                hand_hot.push(HotHandSlot {
                    slot,
                    req_opp_tags: h_opp_tags,
                    req_act_tags: h_act_tags,
                    flags: hhflags,
                });
                let all_htags = h_opp_tags | h_act_tags;
                let sidecar_hand_ok = h_opp_exact
                    && per_stat_filter.is_none()
                    && (if is_mean {
                        mean_is_net_bb || mean_is_ev_net_bb
                    } else {
                        h_act_exact
                    });
                if !sidecar_hand_ok {
                    sidecar_all_hand_exact = false;
                }
                if !h_opp_exact || !h_act_exact || per_stat_filter.is_some() || is_mean {
                    all_hand_exact_flags = false;
                    only_acted_pre_vpip_pfr = false;
                } else {
                    if (all_htags & (HTAG_ACTED_FLOP | HTAG_NFLOP_2)) != 0 {
                        only_acted_pre_vpip_pfr = false;
                    }
                    if (all_htags & (HTAG_SAW_FLOP | HTAG_WTSD)) != 0 {
                        acted_pre_needs_saw_flop = true;
                    }
                    if (all_htags & HTAG_PFR) != 0 {
                        acted_pre_needs_pfr = true;
                    }
                }
                let h_st = hand_pred_max_street(&def.opp)
                    .max(hand_pred_max_street(&def.act))
                    .max(mean_street)
                    .max((min_max_street > 0).then_some(min_max_street.min(3)))
                    .max(if per_stat_dec_stack { Some(3) } else { None });
                if let Some(st) = h_st {
                    needs_replay = true;
                    has_hand_replay = true;
                    replay_opts.max_street = replay_opts.max_street.max(st);
                    if st > 1 {
                        all_hand_exact_flags = false;
                    }
                    let h_board = if (h_opp_tags
                        & (HTAG_SAW_FLOP | HTAG_ACTED_FLOP | HTAG_WTSD | HTAG_NFLOP_2))
                        != 0
                    {
                        3
                    } else {
                        0
                    };
                    min_board_intersection = min_board_intersection.min(h_board);
                }
            } else {
                all_hand_exact_flags = false;
                only_acted_pre_vpip_pfr = false;
                needs_replay = true;
                has_any_dec_stat = true;

                // Track sidecar eligibility for decision stats
                let is_mean = matches!(def.value_mode, StatValueMode::Mean { .. });
                let no_lines = req_line_id == u16::MAX && req_curr_line_id == u16::MAX;
                let band_ok = opp_band.is_none_or(|b| {
                    field_supported_by_dec_num_sidecar(b.field)
                        && b.divisor
                            .is_none_or(field_supported_by_dec_num_sidecar)
                });
                let cmp_ok = fast_cmp.is_none_or(|c| {
                    field_supported_by_dec_num_sidecar(c.lhs)
                        && field_supported_by_dec_num_sidecar(c.rhs)
                });
                let act_band_ok = act_band.is_none_or(|b| {
                    field_supported_by_dec_num_sidecar(b.field)
                        && b.divisor
                            .is_none_or(field_supported_by_dec_num_sidecar)
                });
                if pos_mask_valid {
                    if !exact_opp
                        || !exact_act
                        || !no_lines
                        || per_stat_filter.is_some()
                        || is_mean
                        || opp_band.is_some()
                        || fast_cmp.is_some()
                        || act_band.is_some()
                    {
                        sidecar_all_dec_tag_exact = false;
                    }
                    if !exact_opp
                        || !exact_act
                        || !no_lines
                        || per_stat_filter.is_some()
                        || is_mean
                        || !band_ok
                        || !cmp_ok
                        || !act_band_ok
                    {
                        sidecar_all_dec_num_supported = false;
                    }
                }

                match def.scope {
                    StatScope::Preflop => {}
                    StatScope::Flop => {
                        replay_opts.max_street = replay_opts.max_street.max(1);
                        st_pf |= pf_flags::SAW_FLOP;
                        st_board = 3;
                    }
                    StatScope::Turn => {
                        replay_opts.max_street = replay_opts.max_street.max(2);
                        st_pf |= pf_flags::SAW_TURN;
                        st_board = 4;
                    }
                    StatScope::River => {
                        replay_opts.max_street = 3;
                        st_pf |= pf_flags::SAW_RIVER;
                        st_board = 5;
                    }
                    StatScope::Postflop => {
                        replay_opts.max_street = 3;
                        st_pf |= pf_flags::SAW_FLOP;
                        st_board = 3;
                    }
                    StatScope::AnyDecision => {
                        replay_opts.max_street = 3;
                    }
                    StatScope::Hand => unreachable!(),
                }

                let can_group = exact_opp
                    && !def.every_decision
                    && per_stat_filter.is_none()
                    && !is_mean;

                if !pos_mask_valid {
                    // Contradictory HeroPosIn (empty position intersection) — can never match any decision.
                } else if can_group {
                    let (min_nf, max_nf) = match single_scope_street {
                        Some(st) => extract_curr_street_tok_bounds(&def.opp, st),
                        None => (0, 255),
                    };
                    let is_single_street = single_scope_street.is_some();
                    let pmask = if req_pos_mask == 0 {
                        u16::MAX
                    } else {
                        req_pos_mask
                    };
                    let amask = if req_act_mask != 0 { req_act_mask } else { 0x1F };
                    let member = OppGroupMember {
                        slot,
                        req_act_tags,
                        act_band,
                        req_act_mask,
                        exact_act,
                    };
                    for p in 0..16u8 {
                        if (pmask & (1u16 << p)) == 0 {
                            continue;
                        }
                        let key = GlobalOppKey {
                            pos_bucket: p,
                            scope: def.scope,
                            req_dec_tags,
                            req_line_id,
                            req_curr_line_id,
                            min_nonfold_toks: min_nf,
                            max_nonfold_toks: max_nf,
                            band: opp_band,
                            fast_cmp,
                        };
                        let gids = global_group_key_map.entry(key).or_default();
                        let gid = if let Some(&last_gid) = gids.last() {
                            if temp_groups[last_gid].members.len() < 32 {
                                last_gid
                            } else {
                                let new_gid = temp_groups.len();
                                temp_groups.push(TempOppGroup {
                                    req_dec_tags,
                                    is_single_street,
                                    req_line_id,
                                    req_curr_line_id,
                                    min_nonfold_toks: min_nf,
                                    max_nonfold_toks: max_nf,
                                    fast_cmp,
                                    act_to_member_mask: [0u32; 5],
                                    members: Vec::with_capacity(8),
                                });
                                group_placements.push((p, def.scope, req_dec_tags, opp_band));
                                gids.push(new_gid);
                                new_gid
                            }
                        } else {
                            let new_gid = temp_groups.len();
                            temp_groups.push(TempOppGroup {
                                req_dec_tags,
                                is_single_street,
                                req_line_id,
                                req_curr_line_id,
                                min_nonfold_toks: min_nf,
                                max_nonfold_toks: max_nf,
                                fast_cmp,
                                act_to_member_mask: [0u32; 5],
                                members: Vec::with_capacity(8),
                            });
                            group_placements.push((p, def.scope, req_dec_tags, opp_band));
                            gids.push(new_gid);
                            new_gid
                        };
                        let grp = &mut temp_groups[gid];
                        let member_idx = grp.members.len();
                        let mbit = 1u32 << member_idx;
                        for a in 0..5usize {
                            if (amask & (1u8 << a)) != 0 {
                                grp.act_to_member_mask[a] |= mbit;
                            }
                        }
                        grp.members.push(member);
                    }
                } else {
                    let base_hot = HotDecisionSlot {
                        req_dec_tags,
                        req_act_tags,
                        slot,
                        req_line_id,
                        req_curr_line_id,
                        min_nonfold_toks: 0,
                        max_nonfold_toks: 255,
                        req_act_mask,
                        flags: hflags,
                        fast_cmp,
                        act_band,
                    };
                    let push_fb =
                        |st_i: usize,
                         mut h: HotDecisionSlot,
                         table: &mut [[[Vec<(Option<NumericBand>, HotDecisionSlot)>; 16]; 2]; 4]| {
                            let (lo, hi) = extract_curr_street_tok_bounds(
                                &def.opp,
                                Street::from_u8(st_i as u8),
                            );
                            h.min_nonfold_toks = lo;
                            h.max_nonfold_toks = hi;
                            let f_lo = usize::from((h.req_dec_tags & DTAG_FACING_BET) != 0);
                            let f_hi = if (h.req_dec_tags & DTAG_NOT_FACING_BET) != 0 {
                                0
                            } else {
                                1
                            };
                            if f_lo > f_hi {
                                return;
                            }
                            let pmask = if req_pos_mask == 0 {
                                u16::MAX
                            } else {
                                req_pos_mask
                            };
                            for f in f_lo..=f_hi {
                                for p in 0..16usize {
                                    if (pmask & (1u16 << p)) != 0 {
                                        table[st_i][f][p].push((opp_band, h));
                                    }
                                }
                            }
                        };
                    match def.scope {
                        StatScope::Preflop => push_fb(0, base_hot, &mut bucket_fallback),
                        StatScope::Flop => push_fb(1, base_hot, &mut bucket_fallback),
                        StatScope::Turn => push_fb(2, base_hot, &mut bucket_fallback),
                        StatScope::River => push_fb(3, base_hot, &mut bucket_fallback),
                        StatScope::Postflop => {
                            for s in 1..=3 {
                                push_fb(s, base_hot, &mut bucket_fallback);
                            }
                        }
                        StatScope::AnyDecision => {
                            for s in 0..4 {
                                push_fb(s, base_hot, &mut bucket_fallback);
                            }
                        }
                        StatScope::Hand => unreachable!(),
                    }
                }
            }

            if pred_needs_after_hero_fold(&def.opp) || pred_needs_after_hero_fold(&def.act) {
                replay_opts.need_after_hero_fold = true;
            }

            if def.scope != StatScope::Hand {
                if (req_dec_tags & (DTAG_IS_PFA | DTAG_HERO_PFR)) != 0 {
                    st_pf |= pf_flags::PFR;
                }
                if (req_dec_tags & DTAG_HERO_VPIP) != 0 {
                    st_pf |= pf_flags::VPIP;
                }
                dec_pf_intersection &= st_pf;
                min_board_intersection = min_board_intersection.min(st_board);
            }

            stats.push(CompiledPlainStat {
                def: def.clone(),
                opp,
                act,
                per_stat_filter,
            });
        }

        // Flatten TempOppGroup members into contiguous arena & place into 3D dispatch buckets
        let total_members: usize = temp_groups.iter().map(|g| g.members.len()).sum();
        let mut group_members_arena: Vec<OppGroupMember> = Vec::with_capacity(total_members);
        let mut opp_group_spans: Vec<(u32, u8)> = Vec::with_capacity(temp_groups.len());
        let mut built_groups: Vec<OppGroup> = Vec::with_capacity(temp_groups.len());

        for (gid, tg) in temp_groups.into_iter().enumerate() {
            let start = group_members_arena.len() as u32;
            let len = tg.members.len() as u8;
            group_members_arena.extend(tg.members);
            opp_group_spans.push((start, len));
            built_groups.push(OppGroup {
                req_dec_tags: tg.req_dec_tags,
                group_id: gid as u32,
                members_start: start,
                members_len: len,
                is_single_street: tg.is_single_street,
                req_line_id: tg.req_line_id,
                req_curr_line_id: tg.req_curr_line_id,
                min_nonfold_toks: tg.min_nonfold_toks,
                max_nonfold_toks: tg.max_nonfold_toks,
                fast_cmp: tg.fast_cmp,
                act_to_member_mask: tg.act_to_member_mask,
            });
        }

        for (gid, &(pos_b, scope, req_tags, band)) in group_placements.iter().enumerate() {
            let f_lo = usize::from((req_tags & DTAG_FACING_BET) != 0);
            let f_hi = if (req_tags & DTAG_NOT_FACING_BET) != 0 {
                0
            } else {
                1
            };
            if f_lo > f_hi {
                continue;
            }
            let p = pos_b as usize;
            let mut push_st = |st_i: usize| {
                for f in f_lo..=f_hi {
                    bucket_groups[st_i][f][p].push((band, gid));
                }
            };
            match scope {
                StatScope::Preflop => push_st(0),
                StatScope::Flop => push_st(1),
                StatScope::Turn => push_st(2),
                StatScope::River => push_st(3),
                StatScope::Postflop => {
                    for s in 1..=3 {
                        push_st(s);
                    }
                }
                StatScope::AnyDecision => {
                    for s in 0..4 {
                        push_st(s);
                    }
                }
                StatScope::Hand => {}
            }
        }

        let street_pos_hot: [[[DecisionBucket; 16]; 2]; 4] = std::array::from_fn(|st_i| {
            std::array::from_fn(|f| {
                std::array::from_fn(|p| {
                    let gs: Vec<(Option<NumericBand>, OppGroup)> =
                        std::mem::take(&mut bucket_groups[st_i][f][p])
                            .into_iter()
                            .map(|(b, gid)| (b, built_groups[gid]))
                            .collect();
                    let fb = std::mem::take(&mut bucket_fallback[st_i][f][p]);
                    DecisionBucket::build(gs, fb)
                })
            })
        });

        let replay_req_pf_flags = if !has_hand_replay && has_any_dec_stat {
            dec_pf_intersection
        } else {
            0
        };
        let replay_min_board_len = if needs_replay && min_board_intersection != u8::MAX {
            min_board_intersection
        } else {
            0
        };

        if needs_hole_cards || (replay_opts.line_mask & (1u8 << 5)) != 0 {
            sidecar_reconstruct_lines_ok = false;
            sidecar_reconstruct_plus_num_ok = false;
        }

        Self {
            stats,
            hand_hot,
            street_pos_hot,
            group_members_arena,
            opp_group_spans,
            cached_lines,
            cached_curr_lines,
            needs_replay,
            needs_hole_cards,
            any_per_stat_dec_stack_filter,
            simple_hand_flags_only: all_hand_exact_flags && !has_any_dec_stat,
            only_acted_pre_vpip_pfr: only_acted_pre_vpip_pfr && !has_any_dec_stat,
            acted_pre_needs_saw_flop,
            acted_pre_needs_pfr,
            sidecar_all_hand_exact,
            sidecar_all_dec_tag_exact,
            sidecar_all_dec_num_supported,
            sidecar_reconstruct_lines_ok,
            sidecar_reconstruct_plus_num_ok,
            any_per_stat_num_stack_filter,
            uses_hero_street_line,
            has_any_dec_stat,
            min_max_street,
            replay_req_pf_flags,
            replay_min_board_len,
            replay_pos_mask: if has_hand_replay {
                u16::MAX
            } else {
                replay_pos_mask
            },
            replay_opts,
            first_req_dec_tags,
            first_req_pos_mask,
        }
    }

    #[inline]
    pub(crate) fn sidecar_mode<A: StatAccSink>(
        &self,
        global_filter: &CompiledFilter,
        apply_overlays: bool,
    ) -> SidecarExecMode {
        if apply_overlays || self.needs_hole_cards || global_filter.only_with_hole_cards {
            return SidecarExecMode::FullReplay;
        }
        let needs_num_stacks = filter_needs_dec_num_stacks(global_filter);
        // Tier 1 & 2 (Lean direct tag paths — fastest, zero HandScratch hydration):
        if self.sidecar_all_hand_exact {
            if !self.has_any_dec_stat {
                if !needs_num_stacks && !global_filter.has_decision_stack_filter() {
                    return SidecarExecMode::HandTagsOnly;
                }
                if !global_filter.has_decision_stack_filter() {
                    return SidecarExecMode::HotDecisionsPlusNumeric;
                }
                if self.sidecar_reconstruct_plus_num_ok {
                    return SidecarExecMode::ReconstructFromLinesPlusNum;
                }
                return SidecarExecMode::FullReplay;
            }
            if self.sidecar_all_dec_tag_exact
                && !needs_num_stacks
                && !global_filter.has_decision_stack_filter()
            {
                return SidecarExecMode::HotDecisionsOnly;
            }
        }
        // Tier 3 (Lean HandScratch reconstruction from decisions_lines.bin — works on Lean AND Full!):
        if self.sidecar_reconstruct_lines_ok
            && !needs_num_stacks
            && !self.any_per_stat_num_stack_filter
        {
            return SidecarExecMode::ReconstructFromLines;
        }
        // Tier 4 (Full direct tag + numeric band path — zero HandScratch hydration for wide7000 etc.):
        if self.sidecar_all_hand_exact && self.sidecar_all_dec_num_supported {
            return SidecarExecMode::HotDecisionsPlusNumeric;
        }
        // Tier 5 (Full HandScratch reconstruction from decisions_lines.bin + decisions_num.bin v2):
        if self.sidecar_reconstruct_plus_num_ok {
            return SidecarExecMode::ReconstructFromLinesPlusNum;
        }
        SidecarExecMode::FullReplay
    }

    #[inline]
    pub(crate) fn replay_opts_for_filter(&self, filter: &CompiledFilter) -> ReplayOpts {
        let mut opts = self.replay_opts;
        if filter.has_decision_stack_filter() {
            opts.max_street = 3;
            opts.need_after_hero_fold |= filter.needs_starting_eff_stack();
        }
        opts
    }

    #[inline]
    #[allow(dead_code)]
    pub fn hand_needs_replay(
        &self,
        player: &PlayerHandRec,
        global_filter: &CompiledFilter,
    ) -> bool {
        global_filter.has_decision_stack_filter()
            || (self.needs_replay
                && (player.preflop_flags & self.replay_req_pf_flags) == self.replay_req_pf_flags)
    }

    #[inline]
    pub fn hand_needs_replay_for_hand(
        &self,
        hand: &HandRec,
        player: &PlayerHandRec,
        global_filter: &CompiledFilter,
    ) -> bool {
        if global_filter.has_decision_stack_filter() || self.any_per_stat_dec_stack_filter {
            return true;
        }
        if !self.needs_replay {
            return false;
        }
        let hero_pos_bit = 1u16 << (canonical_hero_position(hand, player) & 15);
        hand.board_lens[0] >= self.replay_min_board_len
            && (self.replay_pos_mask == u16::MAX || (self.replay_pos_mask & hero_pos_bit) != 0)
            && (player.preflop_flags & self.replay_req_pf_flags) == self.replay_req_pf_flags
    }

    #[inline]
    pub(crate) fn hand_needs_replay_for_sink<A: StatAccSink>(
        &self,
        hand: &HandRec,
        player: &PlayerHandRec,
        global_filter: &CompiledFilter,
    ) -> bool {
        if global_filter.has_decision_stack_filter() || self.any_per_stat_dec_stack_filter {
            return true;
        }
        if !self.needs_replay {
            return false;
        }
        if !A::NEEDS_EXTENDED
            && self.only_acted_pre_vpip_pfr
            && !global_filter.has_any_stack_filter
            && exact_preflop_flags_without_replay(
                hand,
                player,
                self.acted_pre_needs_saw_flop,
                self.acted_pre_needs_pfr,
            )
            .is_some()
        {
            return false;
        }
        let hero_pos_bit = 1u16 << (canonical_hero_position(hand, player) & 15);
        hand.board_lens[0] >= self.replay_min_board_len
            && (self.replay_pos_mask == u16::MAX || (self.replay_pos_mask & hero_pos_bit) != 0)
            && (player.preflop_flags & self.replay_req_pf_flags) == self.replay_req_pf_flags
    }

    /// Evaluate a single hand for `player` using legacy scratch/slice buffers (used by `pot_report.rs`, `drilldown.rs` & unit tests).
    /// Reuses a thread-local `EvalState` so WS3 callers incur ZERO per-hand heap allocations.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn eval_hand_into(
        &self,
        hand: &HandRec,
        player: &PlayerHandRec,
        events: &[EventV2Rec],
        global_filter: &CompiledFilter,
        scratch: &mut HandScratch,
        _fired: &mut [u32],
        _fired_epoch: u32,
        accs: &mut [StatAccumulator],
    ) {
        if !global_filter.matches_hand(hand, player) {
            return;
        }
        let need_replay = self.hand_needs_replay_for_hand(hand, player, global_filter);
        if !need_replay && self.hand_hot.is_empty() {
            return;
        }
        if need_replay {
            let opts = self.replay_opts_for_filter(global_filter);
            scratch.replay_with_opts(hand, player, events, opts);
        } else {
            scratch.reset_for_no_replay(player);
        }
        LEGACY_EVAL_STATE.with(|cell| {
            let mut state = cell.borrow_mut();
            state.ensure_for(self);
            self.eval_replayed_hand_into_fast(
                hand,
                player,
                global_filter,
                scratch,
                &mut state,
                accs,
                false,
            );
        });
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn eval_hand_into_cached(
        &self,
        hand: &HandRec,
        player: &PlayerHandRec,
        events: &[EventV2Rec],
        global_filter: &CompiledFilter,
        scratch: &mut HandScratch,
        _fired: &mut [u32],
        _line_cache: &mut [u32],
        _fired_epoch: u32,
        accs: &mut [StatAccumulator],
    ) {
        if !global_filter.matches_hand(hand, player) {
            return;
        }
        let need_replay = self.hand_needs_replay_for_hand(hand, player, global_filter);
        if !need_replay && self.hand_hot.is_empty() {
            return;
        }
        if need_replay {
            let opts = self.replay_opts_for_filter(global_filter);
            scratch.replay_with_opts(hand, player, events, opts);
        } else {
            scratch.reset_for_no_replay(player);
        }
        LEGACY_EVAL_STATE.with(|cell| {
            let mut state = cell.borrow_mut();
            state.ensure_for(self);
            self.eval_replayed_hand_into_fast(
                hand,
                player,
                global_filter,
                scratch,
                &mut state,
                accs,
                false,
            );
        });
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_replayed_hand_into(
        &self,
        hand: &HandRec,
        player: &PlayerHandRec,
        global_filter: &CompiledFilter,
        scratch: &HandScratch,
        _fired: &mut [u32],
        _line_cache: &mut [u32],
        _fired_epoch: u32,
        accs: &mut [StatAccumulator],
    ) {
        LEGACY_EVAL_STATE.with(|cell| {
            let mut state = cell.borrow_mut();
            state.ensure_for(self);
            self.eval_replayed_hand_into_fast(
                hand,
                player,
                global_filter,
                scratch,
                &mut state,
                accs,
                false,
            );
        });
    }

    /// Fast-path evaluation for a single seat using a pre-allocated worker `EvalState`
    /// (`FieldBandIndex` + `MulCmpIndex` + `LineSubgroup` + deduplicated `OppGroup` + `group_opps` + `curr_line_cache`).
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_hand_into_fast<A: StatAccSink>(
        &self,
        hand: &HandRec,
        player: &PlayerHandRec,
        events: &[EventV2Rec],
        global_filter: &CompiledFilter,
        scratch: &mut HandScratch,
        state: &mut EvalState,
        accs: &mut [A],
    ) {
        if !global_filter.matches_hand(hand, player) {
            return;
        }
        if !A::NEEDS_EXTENDED && self.only_acted_pre_vpip_pfr && !global_filter.has_any_stack_filter {
            if let Some((acted_pre, vpip, pfr, saw_flop)) = exact_preflop_flags_without_replay(
                hand,
                player,
                self.acted_pre_needs_saw_flop,
                self.acted_pre_needs_pfr,
            ) {
                scratch.reset_for_no_replay(player);
                scratch.acted_pre = acted_pre;
                scratch.vpip = vpip;
                scratch.pfr = pfr;
                scratch.saw_flop = saw_flop;
                self.eval_replayed_hand_into_fast(
                    hand,
                    player,
                    global_filter,
                    scratch,
                    state,
                    accs,
                    true,
                );
                return;
            }
        }
        let need_replay = self.hand_needs_replay_for_hand(hand, player, global_filter);
        if !need_replay && self.hand_hot.is_empty() {
            return;
        }
        if need_replay {
            let opts = self.replay_opts_for_filter(global_filter);
            scratch.replay_with_opts(hand, player, events, opts);
        } else {
            scratch.reset_for_no_replay(player);
        }
        self.eval_replayed_hand_into_fast(hand, player, global_filter, scratch, state, accs, true);
    }

    /// Core evaluation of an ALREADY-REPLAYED `HandScratch` (used by BOTH single-seat AND multi-seat replay!).
    /// When `use_group_opps` is `true`, `OppGroup` opportunity counts are accumulated into `state.group_opps`
    /// (flushable once at worker end); when `false` (per-player / multi-subject mode), `accs[slot].opps` is incremented directly.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_replayed_hand_into_fast<A: StatAccSink>(
        &self,
        hand: &HandRec,
        player: &PlayerHandRec,
        global_filter: &CompiledFilter,
        scratch: &HandScratch,
        state: &mut EvalState,
        accs: &mut [A],
        use_group_opps: bool,
    ) {
        if self.hand_hot.is_empty() && scratch.decisions.is_empty() {
            return;
        }
        let fired_epoch = state.next_hand_epoch();
        let bb = hand.bb_units.max(1) as f64;
        let inv_bb = if A::NEEDS_EV { 1.0 / bb } else { 0.0 };
        let net_bb = if A::NEEDS_EV {
            (player.net_units as f64) * inv_bb
        } else {
            0.0
        };
        let ev_net_bb = if A::NEEDS_EV {
            (player.ev_net_units as f64) * inv_bb
        } else {
            0.0
        };
        let (net_cur, ev_cur, won_any, went_sd, won_sd, lost_sd) = if A::NEEDS_EXTENDED {
            (
                (player.net_units as f64) * (1.0 / UNIT_SCALE as f64),
                (player.ev_net_units as f64) * (1.0 / UNIT_SCALE as f64),
                u64::from((player.preflop_flags & pf_flags::WON_ANY_POT) != 0),
                u64::from((player.preflop_flags & pf_flags::WENT_TO_SD) != 0),
                u64::from((player.preflop_flags & pf_flags::WON_AT_SD) != 0),
                u64::from((player.preflop_flags & pf_flags::LOST_AT_SD) != 0),
            )
        } else {
            (0.0, 0.0, 0, 0, 0, 0)
        };
        let cached_lines = self.cached_lines.as_slice();
        let cached_curr_lines = self.cached_curr_lines.as_slice();

        // 1. Hand-scope stats
        if !self.hand_hot.is_empty() {
            let matches_stacks = |filter: &CompiledFilter| {
                !filter.has_any_stack_filter
                    || filter.matches_hand_level_stacks(
                        scratch.first_dec_own_stack as f64 / bb,
                        scratch.first_dec_eff_stack as f64 / bb,
                        scratch.first_dec_eff_vpip as f64 / bb,
                        scratch.first_dec_pairwise as f64 / bb,
                        player.starting_stack as f64 / bb,
                        scratch.starting_eff_stack as f64 / bb,
                    )
            };
            if matches_stacks(global_filter) {
                let htags = compute_hand_tags(player, scratch);
                let view = EvalView {
                    hand,
                    player,
                    scratch,
                    dec: None,
                    allin_mode: global_filter.allin_mode,
                };
                let hand_st_ev = if A::NEEDS_EXTENDED {
                    [
                        ((player.ev_net_units + scratch.hero_net_invested_at_street[0]) as f64)
                            * inv_bb,
                        ((player.ev_net_units + scratch.hero_net_invested_at_street[1]) as f64)
                            * inv_bb,
                        ((player.ev_net_units + scratch.hero_net_invested_at_street[2]) as f64)
                            * inv_bb,
                        ((player.ev_net_units + scratch.hero_net_invested_at_street[3]) as f64)
                            * inv_bb,
                    ]
                } else {
                    [0.0; 4]
                };
                for &hh in &self.hand_hot {
                    if (htags & hh.req_opp_tags) != hh.req_opp_tags {
                        continue;
                    }
                    let slot = hh.slot;
                    if (hh.flags & (1 << 2)) != 0 {
                        if let Some(pf) = &self.stats[slot].per_stat_filter {
                            if !pf.matches_hand(hand, player) || !matches_stacks(pf) {
                                continue;
                            }
                        }
                    }
                    if (hh.flags & (1 << 0)) == 0
                        && !self.stats[slot].opp.eval_with_cache(
                            &view,
                            cached_lines,
                            &mut state.line_cache,
                            fired_epoch,
                        )
                    {
                        continue;
                    }
                    let acc = &mut accs[slot];
                    acc.add_opps(1);
                    let matched = if (hh.flags & (1 << 3)) != 0 {
                        if let StatValueMode::Mean { field, .. } = self.stats[slot].def.value_mode {
                            acc.add_value(view.read_field(field));
                        }
                        true
                    } else if (hh.flags & (1 << 1)) != 0 {
                        (htags & hh.req_act_tags) == hh.req_act_tags
                    } else {
                        self.stats[slot].act.eval_with_cache(
                            &view,
                            cached_lines,
                            &mut state.line_cache,
                            fired_epoch,
                        )
                    };
                    if matched {
                        acc.record_action(
                            net_bb,
                            ev_net_bb,
                            ev_net_bb,
                            net_bb,
                            &hand_st_ev,
                            net_cur,
                            ev_cur,
                            won_any,
                            went_sd,
                            won_sd,
                            lost_sd,
                        );
                    }
                }
            }
        }

        // 2. Decision-scope stats via 3D [street][facing][hero_pos] + FieldBandIndex + MulCmpIndex + OppGroup!
        if !scratch.decisions.is_empty() {
            let hero_pos_i = (canonical_hero_position(hand, player) & 15) as usize;
            let mut st_ev_bb_cached: Option<[f64; 4]> = None;
            let opp_mark = fired_epoch.wrapping_mul(2);
            let act_mark = opp_mark | 1;
            let members_arena = self.group_members_arena.as_slice();

            for dec in &scratch.decisions {
                let st_i = (dec.street as usize).min(3);
                let bucket = &self.street_pos_hot[st_i][usize::from(dec.to_call > 0)][hero_pos_i];
                if bucket.is_empty {
                    continue;
                }
                let matches_stacks = |filter: &CompiledFilter| {
                    !filter.has_decision_stack_filter()
                        || filter.matches_decision_stacks(
                            dec.own_stack_before as f64 / bb,
                            dec.eff_stack_at_decision as f64 / bb,
                            dec.eff_stack_vpiped as f64 / bb,
                            dec.pairwise_eff_stack as f64 / bb,
                            player.starting_stack as f64 / bb,
                            scratch.starting_eff_stack as f64 / bb,
                        )
                };
                if !matches_stacks(global_filter) {
                    continue;
                }

                let dec_epoch = state.next_dec_epoch();
                let dec_tags =
                    compute_dec_tags(hand, dec, player, scratch, global_filter.allin_mode);
                let tok_nf = dec.street_nonfold_tok_end;
                let act_bit = ActionMask::from_action(dec.action).0;
                let act_idx = action_to_idx(dec.action);
                let single_dec_on_street = dec.nth == 0 && dec.is_last_for_hero_on_street;
                let view = EvalView {
                    hand,
                    player,
                    scratch,
                    dec: Some(dec),
                    allin_mode: global_filter.allin_mode,
                };
                let ev_node_bb = if A::NEEDS_EV {
                    (dec.ev_from_node_units as f64) * inv_bb
                } else {
                    0.0
                };
                let net_node_bb = if A::NEEDS_EV {
                    (dec.net_from_node_units as f64) * inv_bb
                } else {
                    0.0
                };

                let mut eval_groups_and_fallback =
                    |groups: &[OppGroup],
                     fallback: &[HotDecisionSlot],
                     skip_lines: bool,
                     skip_fast_cmp: bool,
                     state: &mut EvalState| {
                        for g in groups {
                            if (dec_tags & g.req_dec_tags) != g.req_dec_tags
                                || tok_nf < g.min_nonfold_toks
                                || tok_nf > g.max_nonfold_toks
                            {
                                continue;
                            }
                            let gid = g.group_id as usize;
                            let fast_single = single_dec_on_street && g.is_single_street;
                            let already_opp = if fast_single {
                                false
                            } else {
                                let ao = state.group_fired_opp[gid] == fired_epoch;
                                if ao {
                                    if let Some(ai) = act_idx {
                                        if (g.act_to_member_mask[ai]
                                            & !state.group_fired_act[gid])
                                            == 0
                                        {
                                            continue;
                                        }
                                    } else {
                                        continue;
                                    }
                                }
                                ao
                            };
                            if !skip_lines {
                                if g.req_line_id != u16::MAX
                                    && !eval_cached_prior_line(
                                        g.req_line_id,
                                        cached_lines,
                                        &mut state.line_cache,
                                        fired_epoch,
                                        scratch,
                                        player.seat_idx,
                                        global_filter.allin_mode,
                                    )
                                {
                                    continue;
                                }
                                if g.req_curr_line_id != u16::MAX
                                    && !eval_cached_curr_line(
                                        g.req_curr_line_id,
                                        cached_curr_lines,
                                        &mut state.curr_line_cache,
                                        dec_epoch,
                                        dec,
                                        scratch,
                                        player.seat_idx,
                                        global_filter.allin_mode,
                                    )
                                {
                                    continue;
                                }
                            }
                            if !skip_fast_cmp {
                                if let Some(fc) = g.fast_cmp {
                                    if !fc.matches(&view) {
                                        continue;
                                    }
                                }
                            }
                            let m_start = g.members_start as usize;
                            let g_members =
                                &members_arena[m_start..m_start + g.members_len as usize];
                            if fast_single {
                                if use_group_opps {
                                    state.group_opps[gid] += 1;
                                } else {
                                    for m in g_members {
                                        accs[m.slot].add_opps(1);
                                    }
                                }
                            } else if !already_opp {
                                state.group_fired_opp[gid] = fired_epoch;
                                state.group_fired_act[gid] = 0;
                                if use_group_opps {
                                    state.group_opps[gid] += 1;
                                } else {
                                    for m in g_members {
                                        accs[m.slot].add_opps(1);
                                    }
                                }
                            }
                            if let Some(ai) = act_idx {
                                let mut cand = if fast_single {
                                    g.act_to_member_mask[ai]
                                } else {
                                    g.act_to_member_mask[ai] & !state.group_fired_act[gid]
                                };
                                while cand != 0 {
                                    let k = cand.trailing_zeros() as usize;
                                    cand &= cand - 1;
                                    let m = &g_members[k];
                                    if (dec_tags & m.req_act_tags) != m.req_act_tags {
                                        continue;
                                    }
                                    if let Some(ab) = m.act_band {
                                        if !ab.matches(&view) {
                                            continue;
                                        }
                                    }
                                    if !m.exact_act
                                        && !self.stats[m.slot].act.eval_with_cache(
                                            &view,
                                            cached_lines,
                                            &mut state.line_cache,
                                            fired_epoch,
                                        )
                                    {
                                        continue;
                                    }
                                    if !fast_single {
                                        state.group_fired_act[gid] |= 1u32 << k;
                                    }
                                    let st_ev = if A::NEEDS_EXTENDED {
                                        *st_ev_bb_cached.get_or_insert_with(|| {
                                            [
                                                ((player.ev_net_units
                                                    + scratch.hero_net_invested_at_street[0])
                                                    as f64)
                                                    * inv_bb,
                                                ((player.ev_net_units
                                                    + scratch.hero_net_invested_at_street[1])
                                                    as f64)
                                                    * inv_bb,
                                                ((player.ev_net_units
                                                    + scratch.hero_net_invested_at_street[2])
                                                    as f64)
                                                    * inv_bb,
                                                ((player.ev_net_units
                                                    + scratch.hero_net_invested_at_street[3])
                                                    as f64)
                                                    * inv_bb,
                                            ]
                                        })
                                    } else {
                                        [0.0; 4]
                                    };
                                    accs[m.slot].record_action(
                                        net_bb,
                                        ev_net_bb,
                                        ev_node_bb,
                                        net_node_bb,
                                        &st_ev,
                                        net_cur,
                                        ev_cur,
                                        won_any,
                                        went_sd,
                                        won_sd,
                                        lost_sd,
                                    );
                                }
                            }
                        }

                        for h in fallback {
                            if (dec_tags & h.req_dec_tags) != h.req_dec_tags
                                || tok_nf < h.min_nonfold_toks
                                || tok_nf > h.max_nonfold_toks
                            {
                                continue;
                            }
                            let slot = h.slot;
                            let is_every = (h.flags & HOT_EVERY) != 0;
                            if !is_every && state.fired[slot] == act_mark {
                                continue;
                            }
                            if !skip_lines {
                                if h.req_line_id != u16::MAX
                                    && !eval_cached_prior_line(
                                        h.req_line_id,
                                        cached_lines,
                                        &mut state.line_cache,
                                        fired_epoch,
                                        scratch,
                                        player.seat_idx,
                                        global_filter.allin_mode,
                                    )
                                {
                                    continue;
                                }
                                if h.req_curr_line_id != u16::MAX
                                    && !eval_cached_curr_line(
                                        h.req_curr_line_id,
                                        cached_curr_lines,
                                        &mut state.curr_line_cache,
                                        dec_epoch,
                                        dec,
                                        scratch,
                                        player.seat_idx,
                                        global_filter.allin_mode,
                                    )
                                {
                                    continue;
                                }
                            }
                            if !skip_fast_cmp {
                                if let Some(fc) = h.fast_cmp {
                                    if !fc.matches(&view) {
                                        continue;
                                    }
                                }
                            }
                            if (h.flags & HOT_HAS_FILTER) != 0 {
                                if let Some(pf) = &self.stats[slot].per_stat_filter {
                                    if !pf.matches_hand(hand, player) || !matches_stacks(pf) {
                                        continue;
                                    }
                                }
                            }
                            if (h.flags & HOT_EXACT_OPP) == 0
                                && !self.stats[slot].opp.eval_with_cache(
                                    &view,
                                    cached_lines,
                                    &mut state.line_cache,
                                    fired_epoch,
                                )
                            {
                                continue;
                            }
                            let acc = &mut accs[slot];
                            let already_opp = !is_every && state.fired[slot] == opp_mark;
                            if !already_opp {
                                acc.add_opps(1);
                                if !is_every {
                                    state.fired[slot] = opp_mark;
                                }
                            }
                            let matched_action = if (h.flags & HOT_IS_MEAN) != 0 {
                                if !already_opp {
                                    if let StatValueMode::Mean { field, .. } =
                                        self.stats[slot].def.value_mode
                                    {
                                        acc.add_value(view.read_field(field));
                                    }
                                }
                                true
                            } else if h.req_act_mask != 0 && (h.req_act_mask & act_bit) == 0 {
                                false
                            } else if (dec_tags & h.req_act_tags) != h.req_act_tags {
                                false
                            } else if h.act_band.is_some_and(|ab| !ab.matches(&view)) {
                                false
                            } else if (h.flags & HOT_EXACT_ACT) != 0 {
                                true
                            } else {
                                self.stats[slot].act.eval_with_cache(
                                    &view,
                                    cached_lines,
                                    &mut state.line_cache,
                                    fired_epoch,
                                )
                            };
                            if matched_action {
                                if !is_every {
                                    state.fired[slot] = act_mark;
                                }
                                let st_ev = if A::NEEDS_EXTENDED {
                                    *st_ev_bb_cached.get_or_insert_with(|| {
                                        [
                                            ((player.ev_net_units
                                                + scratch.hero_net_invested_at_street[0])
                                                as f64)
                                                * inv_bb,
                                            ((player.ev_net_units
                                                + scratch.hero_net_invested_at_street[1])
                                                as f64)
                                                * inv_bb,
                                            ((player.ev_net_units
                                                + scratch.hero_net_invested_at_street[2])
                                                as f64)
                                                * inv_bb,
                                            ((player.ev_net_units
                                                + scratch.hero_net_invested_at_street[3])
                                                as f64)
                                                * inv_bb,
                                        ]
                                    })
                                } else {
                                    [0.0; 4]
                                };
                                acc.record_action(
                                    net_bb,
                                    ev_net_bb,
                                    ev_node_bb,
                                    net_node_bb,
                                    &st_ev,
                                    net_cur,
                                    ev_cur,
                                    won_any,
                                    went_sd,
                                    won_sd,
                                    lost_sd,
                                );
                            }
                        }
                    };

                // 2a. O(log B + K) FieldBandIndex dispatch: evaluate each (field, divisor) ONCE!
                for fi in &bucket.field_indices {
                    if (dec_tags & fi.common_req_dec_tags) != fi.common_req_dec_tags {
                        continue;
                    }
                    let val = NumericBand::eval_expr(fi.field, fi.divisor, &view);
                    if val.is_nan() {
                        continue;
                    }
                    let mut idx = fi.bands.partition_point(|b| b.low <= val);
                    while idx > 0 {
                        idx -= 1;
                        let b = &fi.bands[idx];
                        if b.prefix_max_high < val {
                            break;
                        }
                        if val <= b.high {
                            eval_groups_and_fallback(&b.groups, &b.fallback, false, false, state);
                        }
                    }
                }

                // 2b. Monotone MulCmpIndex dispatch: evaluate (lhs, rhs) ONCE and stop on first failure!
                for mi in &bucket.mul_cmp_indices {
                    if (dec_tags & mi.common_req_dec_tags) != mi.common_req_dec_tags {
                        continue;
                    }
                    let lv = view.read_field(mi.lhs);
                    let rv = view.read_field(mi.rhs);
                    if lv.is_nan() || rv.is_nan() {
                        continue;
                    }
                    for e in &mi.entries {
                        let ok = if e.strict_gt {
                            lv > e.factor * rv
                        } else {
                            lv >= e.factor * rv
                        };
                        if !ok {
                            if rv > 0.0 {
                                break;
                            }
                            continue;
                        }
                        eval_groups_and_fallback(&e.groups, &e.fallback, false, true, state);
                    }
                }

                // 2c. Unbanded stats grouped by `(req_line_id, req_curr_line_id)`: test each line ONCE!
                for sg in &bucket.unbanded_lines {
                    if (dec_tags & sg.common_req_dec_tags) != sg.common_req_dec_tags
                        || tok_nf < sg.min_nonfold_toks
                        || tok_nf > sg.max_nonfold_toks
                    {
                        continue;
                    }
                    if sg.req_line_id != u16::MAX
                        && !eval_cached_prior_line(
                            sg.req_line_id,
                            cached_lines,
                            &mut state.line_cache,
                            fired_epoch,
                            scratch,
                            player.seat_idx,
                            global_filter.allin_mode,
                        )
                    {
                        continue;
                    }
                    if sg.req_curr_line_id != u16::MAX
                        && !eval_cached_curr_line(
                            sg.req_curr_line_id,
                            cached_curr_lines,
                            &mut state.curr_line_cache,
                            dec_epoch,
                            dec,
                            scratch,
                            player.seat_idx,
                            global_filter.allin_mode,
                        )
                    {
                        continue;
                    }
                    eval_groups_and_fallback(&sg.groups, &sg.fallback, true, true, state);
                }
            }
        }
    }
}

fn hand_pred_max_street(pred: &Pred) -> Option<u8> {
    match pred {
        Pred::True
        | Pred::False
        | Pred::Walk
        | Pred::WentToSd
        | Pred::WonAnyPot
        | Pred::WonAtSd
        | Pred::LostAtSd
        | Pred::WonNetPositive
        | Pred::AllInHand
        | Pred::HasHoleCards
        | Pred::IsCash
        | Pred::IsTournament
        | Pred::IsPko
        | Pred::HeroPosIn(_)
        | Pred::IsHuTable
        | Pred::IsSbOnBtn
        | Pred::IsHeroByNickname
        | Pred::BoardTextureAll(_)
        | Pred::BoardTextureAny(_)
        | Pred::BoardTextureNone(_)
        | Pred::Combo169In(_)
        | Pred::H2nFlopBoardMask(_)
        | Pred::H2nTurnBoardMask(_)
        | Pred::H2nRiverBoardMask(_)
        | Pred::H2nHandMask { .. } => None,
        Pred::ActedPre
        | Pred::Vpip
        | Pred::Pfr
        | Pred::VpipH2n
        | Pred::Unopened
        | Pred::OpenFirstIn
        | Pred::PotTypeIs(_)
        | Pred::IsPfa
        | Pred::PfaIn
        | Pred::PfaBefore
        | Pred::PfaAllIn
        | Pred::OpenerPosIn(_) => Some(0),
        Pred::SawFlop | Pred::ActedFlop | Pred::Wtsd => Some(1),
        Pred::SawTurn => Some(2),
        Pred::SawRiver => Some(3),
        Pred::HeroStreetLine { street, .. } | Pred::FirstBettorRole { street, .. } => {
            Some((*street as u8).min(3))
        }
        Pred::And(v) | Pred::Or(v) => v.iter().filter_map(hand_pred_max_street).max(),
        Pred::Not(p) => hand_pred_max_street(p),
        // Complex predicates (e.g. ArithCmp/PostflopCategoryIn/LineMatch) use full replay bounds.
        _ => Some(3),
    }
}

#[inline]
pub(crate) fn poll_cancel<F: Fn() -> bool + ?Sized>(flag: &AtomicBool, is_cancelled: &F) -> bool {
    if flag.load(Ordering::Relaxed) {
        return true;
    }
    if is_cancelled() {
        flag.store(true, Ordering::Relaxed);
        return true;
    }
    false
}

/// Check if any card overlays actually exist in memory (O(1) bool check — avoids the 16-byte header false positive).
#[inline]
pub(crate) fn db_has_live_overlays(db: &Database) -> bool {
    db.has_overlays()
}

/// Return the in-memory tombstoned `upload_id` set (O(1), zero SQLite queries!).
pub(crate) fn load_tombstoned_set(db: &Database) -> Result<HashSet<u32>> {
    Ok(db.tombstoned_uploads().clone())
}

fn collect_expr_min_street(
    stat_id: &str,
    registry: &StatRegistry,
    visited: &mut HashSet<String>,
) -> u8 {
    let key = stat_id.to_ascii_lowercase();
    if !visited.insert(key) {
        return 0;
    }
    let Some(StatDef::Expression(edef)) = registry.get(stat_id) else {
        return 0;
    };
    let Ok(ast) = parse_expression(&edef.formula) else {
        return 0;
    };
    expr_min_street_needed(&ast, registry, visited)
}

fn expr_min_street_needed(
    ast: &ExprAst,
    registry: &StatRegistry,
    visited: &mut HashSet<String>,
) -> u8 {
    match ast {
        ExprAst::Const(_)
        | ExprAst::NoData
        | ExprAst::Cases(_)
        | ExprAst::Opps(_)
        | ExprAst::EvFromNodeBb(_)
        | ExprAst::AmountWon(_)
        | ExprAst::AmountWonCurrency(_)
        | ExprAst::WonAnyPotCases(_)
        | ExprAst::WentToSdCases(_)
        | ExprAst::WonAtSdCases(_)
        | ExprAst::LostAtSdCases(_) => 0,
        ExprAst::Value(id) => collect_expr_min_street(id, registry, visited),
        ExprAst::EvTotalNetBb { scope, .. } => match scope {
            EvScopeArg::Street(st) => (*st as u8).min(3),
            _ => 0,
        },
        ExprAst::IsNoData(a)
        | ExprAst::HasData(a)
        | ExprAst::Neg(a)
        | ExprAst::Not(a)
        | ExprAst::Abs(a)
        | ExprAst::Sqrt(a) => expr_min_street_needed(a, registry, visited),
        ExprAst::Pow(a, b)
        | ExprAst::And(a, b)
        | ExprAst::Or(a, b)
        | ExprAst::BinArith { lhs: a, rhs: b, .. }
        | ExprAst::Cmp { lhs: a, rhs: b, .. } => expr_min_street_needed(a, registry, visited)
            .max(expr_min_street_needed(b, registry, visited)),
        ExprAst::Min(v)
        | ExprAst::Max(v)
        | ExprAst::ArgMinIndex(v)
        | ExprAst::ArgMaxIndex(v)
        | ExprAst::Coalesce(v) => v
            .iter()
            .map(|sub| expr_min_street_needed(sub, registry, visited))
            .max()
            .unwrap_or(0),
        ExprAst::If {
            cond,
            then_branch,
            else_branch,
        } => expr_min_street_needed(cond, registry, visited)
            .max(expr_min_street_needed(then_branch, registry, visited))
            .max(expr_min_street_needed(else_branch, registry, visited)),
    }
}

fn expr_ast_needs_extended(
    ast: &ExprAst,
    registry: &StatRegistry,
    visited: &mut HashSet<String>,
) -> bool {
    match ast {
        ExprAst::EvTotalNetBb {
            scope: EvScopeArg::Street(_),
            ..
        }
        | ExprAst::AmountWonCurrency(_)
        | ExprAst::WonAnyPotCases(_)
        | ExprAst::WentToSdCases(_)
        | ExprAst::WonAtSdCases(_)
        | ExprAst::LostAtSdCases(_) => true,
        ExprAst::Value(id)
        | ExprAst::Cases(id)
        | ExprAst::Opps(id)
        | ExprAst::EvTotalNetBb { stat_id: id, .. }
        | ExprAst::EvFromNodeBb(id)
        | ExprAst::AmountWon(id) => {
            let key = id.to_ascii_lowercase();
            if visited.insert(key) {
                if let Some(StatDef::Expression(e)) = registry.get(id) {
                    if let Ok(sub) = e.ast() {
                        return expr_ast_needs_extended(&sub, registry, visited);
                    }
                }
            }
            false
        }
        ExprAst::IsNoData(x)
        | ExprAst::HasData(x)
        | ExprAst::Neg(x)
        | ExprAst::Not(x)
        | ExprAst::Abs(x)
        | ExprAst::Sqrt(x) => expr_ast_needs_extended(x, registry, visited),
        ExprAst::Pow(a, b)
        | ExprAst::And(a, b)
        | ExprAst::Or(a, b)
        | ExprAst::BinArith { lhs: a, rhs: b, .. }
        | ExprAst::Cmp { lhs: a, rhs: b, .. } => {
            expr_ast_needs_extended(a, registry, visited)
                || expr_ast_needs_extended(b, registry, visited)
        }
        ExprAst::Min(v)
        | ExprAst::Max(v)
        | ExprAst::ArgMinIndex(v)
        | ExprAst::ArgMaxIndex(v)
        | ExprAst::Coalesce(v) => v
            .iter()
            .any(|sub| expr_ast_needs_extended(sub, registry, visited)),
        ExprAst::If {
            cond,
            then_branch,
            else_branch,
        } => {
            expr_ast_needs_extended(cond, registry, visited)
                || expr_ast_needs_extended(then_branch, registry, visited)
                || expr_ast_needs_extended(else_branch, registry, visited)
        }
        ExprAst::Const(_) | ExprAst::NoData => false,
    }
}

fn collect_expr_needs_extended(
    stat_id: &str,
    registry: &StatRegistry,
    visited: &mut HashSet<String>,
) -> bool {
    let key = stat_id.to_ascii_lowercase();
    if !visited.insert(key) {
        return false;
    }
    if let Some(StatDef::Expression(e)) = registry.get(stat_id) {
        if let Ok(ast) = e.ast() {
            return expr_ast_needs_extended(&ast, registry, visited);
        }
    }
    false
}

/// Evaluate a single normal pool segment using hand-order scatter + 64-block event superchunks + `MultiSeatScratch`.
#[allow(clippy::too_many_arguments)]
fn scan_one_pool_segment_superchunk<A: StatAccSink, F: Fn() -> bool + Sync>(
    seg: &SegmentReader,
    batch: &CompiledBatch,
    global_filter: &CompiledFilter,
    overlays: &pd_storage::CardOverlayView<'_>,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
    apply_overlays: bool,
    pre_pf: u64,
    pre_board: u8,
    pre_pos_mask: u16,
    replay_opts: ReplayOpts,
    cancel_flag: &AtomicBool,
    is_cancelled: &F,
    multi: &mut MultiSeatScratch,
    state: &mut EvalState,
    blk_buf: &mut Vec<PlayerHandRec>,
    raw_chunk: &mut Vec<u8>,
    hand_order_players: &mut Vec<PlayerHandRec>,
    hand_counts: &mut Vec<u8>,
    overflow_recs: &mut Vec<PlayerHandRec>,
    ev_raw_buf: &mut Vec<u8>,
    ev_buf: &mut Vec<EventV2Rec>,
    accs: &mut [A],
) -> Result<()> {
    let hands = seg.hands();
    let n_blocks = seg.event_block_count();
    let Some((hp_offsets, _)) = seg.hand_players_index() else {
        return Ok(());
    };
    let n_hands = hands.len();
    if n_blocks == 0 || n_hands == 0 || hp_offsets.len() <= n_hands {
        return Ok(());
    }
    let total_slots = hp_offsets[n_hands] as usize;
    if total_slots == 0 {
        return Ok(());
    }
    if hand_order_players.len() < total_slots {
        hand_order_players.resize(total_slots, ZERO_PLAYER_HAND_REC);
    }
    hand_counts.clear();
    hand_counts.resize(n_hands, 0);
    overflow_recs.clear();

    let mut cancelled = false;
    seg.for_each_player_block_bulk_cancellable(Some(cancel_flag), blk_buf, raw_chunk, |blk| {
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
            if pre_pf != 0 && (raw_rec.preflop_flags & pre_pf) != pre_pf {
                continue;
            }
            let hi = raw_rec.hand_local_idx as usize;
            let Some(hand) = hands.get(hi) else {
                continue;
            };
            if has_tombstones && tombstoned.contains(&hand.upload_id) {
                continue;
            }
            if hand.board_lens[0] < pre_board {
                continue;
            }
            if pre_pos_mask != 0
                && (pre_pos_mask & (1u16 << (canonical_hero_position(hand, &raw_rec) & 15))) == 0
            {
                continue;
            }
            let mut rec = raw_rec;
            if apply_overlays {
                if !global_filter.matches_hand_non_card(hand, &rec) {
                    continue;
                }
                overlays.apply(&mut rec);
                if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                    continue;
                }
            } else if !global_filter.matches_hand(hand, &rec) {
                continue;
            }
            let cap = (hp_offsets[hi + 1] - hp_offsets[hi]) as usize;
            let cnt = hand_counts[hi] as usize;
            if cnt < cap && cnt < u8::MAX as usize {
                hand_order_players[hp_offsets[hi] as usize + cnt] = rec;
                hand_counts[hi] = (cnt + 1) as u8;
            } else {
                overflow_recs.push(rec);
            }
        }
    })?;
    if cancelled || poll_cancel(cancel_flag, is_cancelled) {
        return Err(StatsError::Cancelled);
    }

    let is_v2 = seg.is_v2();
    let total_blocks = if is_v2 { n_blocks } else { 1 };
    let mut super_start = 0usize;
    while super_start < total_blocks {
        if poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        let (chunk_end, super_base_off, super_raw_len) = if is_v2 {
            let max_end = (super_start + POOL_EVENT_SUPERCHUNK_BLOCKS).min(n_blocks);
            if let Some((ce, base, raw_len)) =
                seg.read_event_superchunk_raw(super_start, max_end, ev_raw_buf)?
            {
                (ce, base, raw_len)
            } else {
                ((super_start + 1).min(n_blocks), 0, 0)
            }
        } else {
            (1, 0, 0)
        };

        for blk_idx in super_start..chunk_end {
            let (h_start, h_end) = if is_v2 {
                let Some(range) = seg.event_block_hand_range(blk_idx) else {
                    continue;
                };
                range
            } else {
                (0, n_hands)
            };
            let mut blk_loaded = false;
            let mut base_ev_off = 0u64;
            let mut ev_len = 0usize;

            for hi in h_start..h_end {
                if (hi & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                    return Err(StatsError::Cancelled);
                }
                let cnt = hand_counts[hi] as usize;
                if cnt == 0 {
                    continue;
                }
                let start = hp_offsets[hi] as usize;
                let targets = &hand_order_players[start..start + cnt];
                let hand = &hands[hi];
                let any_needs_replay = targets
                    .iter()
                    .any(|rec| batch.hand_needs_replay_for_sink::<A>(hand, rec, global_filter));
                if !any_needs_replay {
                    for rec in targets {
                        batch.eval_hand_into_fast(
                            hand,
                            rec,
                            &[],
                            global_filter,
                            &mut multi.scratch,
                            state,
                            accs,
                        );
                    }
                    continue;
                }
                let fallback_evs: Vec<EventV2Rec>;
                let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                    &[]
                } else if !is_v2 {
                    seg.hand_events(hand)
                } else {
                    if !blk_loaded {
                        let loaded = if super_raw_len > 0 {
                            seg.decompress_event_block_from_superchunk(
                                blk_idx,
                                super_base_off,
                                &ev_raw_buf[..super_raw_len],
                                ev_buf,
                            )?
                        } else {
                            seg.read_event_block_into(blk_idx, ev_buf)?
                        };
                        if let Some((_, _, boff, len)) = loaded {
                            base_ev_off = boff;
                            ev_len = len;
                        }
                        blk_loaded = true;
                    }
                    if let Some(s) = slice_block_events(ev_buf, ev_len, base_ev_off, hand) {
                        s
                    } else {
                        fallback_evs = seg.read_hand_events(hand)?;
                        &fallback_evs
                    }
                };
                eval_hand_targets_into_fast(
                    batch,
                    hand,
                    targets,
                    ev_slice,
                    global_filter,
                    replay_opts,
                    multi,
                    state,
                    accs,
                );
            }
        }
        super_start = chunk_end;
    }

    if !overflow_recs.is_empty() {
        overflow_recs.sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
        let mut ov_cursor = EventCursor::new(seg, ev_buf, None);
        for (idx_o, rec) in overflow_recs.iter().enumerate() {
            if (idx_o & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                return Err(StatsError::Cancelled);
            }
            let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                continue;
            };
            let ev_slice = if batch.hand_needs_replay_for_sink::<A>(hand, rec, global_filter) {
                ov_cursor.read(rec.hand_local_idx, || poll_cancel(cancel_flag, is_cancelled))?
            } else {
                &[]
            };
            batch.eval_hand_into_fast(
                hand,
                rec,
                ev_slice,
                global_filter,
                &mut multi.scratch,
                state,
                accs,
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scan_pool_segments<A: StatAccSink, F>(
    db: &Database,
    batch: &CompiledBatch,
    global_filter: &CompiledFilter,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
    apply_overlays: bool,
    needs_dec_stack: bool,
    pre_pf: u64,
    pre_board: u8,
    cancel_flag: &AtomicBool,
    is_cancelled: &F,
) -> Result<Vec<A>>
where
    F: Fn() -> bool + Sync,
{
    let n_stats = batch.stats.len();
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
        return Ok(vec![A::default(); n_stats]);
    }

    let sidecar_mode = batch.sidecar_mode::<A>(global_filter, apply_overlays);
    let replay_opts = batch.replay_opts_for_filter(global_filter);
    let pre_pos_mask: u16 =
        if batch.hand_hot.is_empty() && !needs_dec_stack && batch.replay_pos_mask != u16::MAX {
            batch.replay_pos_mask
        } else {
            0
        };
    let is_selective = pre_pf != 0
        || pre_board != 0
        || (pre_pos_mask != 0 && pre_pos_mask.count_ones() <= 2);

    // Path 0: Zero-copy pre-replayed sidecar fast-path with sub-segment 8,192-hand work-stealing chunks
    // (eliminates 17-segment vs 18-core E-core straggler tail and unlocks single-segment parallelism).
    if sidecar_mode != SidecarExecMode::FullReplay
        && crate::decisions_sidecar::has_sidecar_files_for_mode::<A>(live_segs[0], sidecar_mode)
    {
        let n_threads = stats_pool().current_num_threads();
        let opened: Vec<Option<crate::decisions_sidecar::SegmentDecisionsSidecar>> = live_segs
            .iter()
            .map(|&seg| {
                crate::decisions_sidecar::open_sidecar_for_segment::<A>(
                    seg,
                    sidecar_mode,
                    global_filter.has_any_stack_filter,
                    has_tombstones,
                )
            })
            .collect();
        let any_opened = opened.iter().any(Option::is_some);
        if any_opened && (live_segs.len() >= 2 || live_segs[0].hands().len() >= 16_384) {
            const POOL_SIDECAR_CHUNK_HANDS: usize = 4_096;
            let do_chunk = live_segs.len() < n_threads * 4;
            let mut tasks: Vec<(usize, usize, usize)> = Vec::with_capacity(live_segs.len() * 16);
            for (si, &seg) in live_segs.iter().enumerate() {
                let n_h = seg.hands().len();
                if n_h == 0 {
                    continue;
                }
                if do_chunk && opened[si].is_some() && n_h > POOL_SIDECAR_CHUNK_HANDS {
                    let mut hs = 0usize;
                    while hs < n_h {
                        let he = (hs + POOL_SIDECAR_CHUNK_HANDS).min(n_h);
                        tasks.push((si, hs, he));
                        hs = he;
                    }
                } else {
                    tasks.push((si, 0, n_h));
                }
            }
            if tasks.is_empty() {
                return Ok(vec![A::default(); n_stats]);
            }
            let next_task = std::sync::atomic::AtomicUsize::new(0);
            let n_workers = n_threads.min(tasks.len()).max(1);
            return stats_pool().install(|| {
                (0..n_workers)
                    .into_par_iter()
                    .map(|_| -> Result<Vec<A>> {
                        let mut accs = vec![A::default(); n_stats];
                        let mut state = EvalState::new(batch);
                        let mut hand_sc = HandScratch::new();
                        let mut no_rep_sc = HandScratch::new();
                        let mut fallback_bufs: Option<(
                            MultiSeatScratch,
                            Vec<PlayerHandRec>,
                            Vec<u8>,
                            Vec<PlayerHandRec>,
                            Vec<u8>,
                            Vec<PlayerHandRec>,
                            Vec<u8>,
                            Vec<EventV2Rec>,
                        )> = None;
                        loop {
                            let tid = next_task.fetch_add(1, Ordering::Relaxed);
                            if tid >= tasks.len() {
                                break;
                            }
                            if poll_cancel(cancel_flag, is_cancelled) {
                                return Err(StatsError::Cancelled);
                            }
                            let (si, hs, he) = tasks[tid];
                            let seg = live_segs[si];
                            if let Some(ref sc) = opened[si] {
                                crate::decisions_sidecar::eval_pool_segment_range_with_sidecar(
                                    seg,
                                    sc,
                                    hs,
                                    he,
                                    batch,
                                    sidecar_mode,
                                    global_filter,
                                    has_tombstones,
                                    tombstoned,
                                    pre_pf,
                                    pre_board,
                                    cancel_flag,
                                    is_cancelled,
                                    &mut state,
                                    &mut hand_sc,
                                    &mut no_rep_sc,
                                    &mut accs,
                                )?;
                            } else {
                                let (multi, blk_buf, raw_chunk, hop, hc, ov, er, eb) =
                                    fallback_bufs.get_or_insert_with(|| {
                                        (
                                            MultiSeatScratch::new(),
                                            Vec::new(),
                                            Vec::new(),
                                            Vec::new(),
                                            Vec::new(),
                                            Vec::new(),
                                            Vec::new(),
                                            Vec::new(),
                                        )
                                    });
                                scan_one_pool_segment_superchunk(
                                    seg,
                                    batch,
                                    global_filter,
                                    &overlays,
                                    has_tombstones,
                                    tombstoned,
                                    apply_overlays,
                                    pre_pf,
                                    pre_board,
                                    pre_pos_mask,
                                    replay_opts,
                                    cancel_flag,
                                    is_cancelled,
                                    multi,
                                    &mut state,
                                    blk_buf,
                                    raw_chunk,
                                    hop,
                                    hc,
                                    ov,
                                    er,
                                    eb,
                                    &mut accs,
                                )?;
                            }
                        }
                        state.flush_group_opps_into(batch, &mut accs);
                        Ok(accs)
                    })
                    .try_reduce(
                        || vec![A::default(); n_stats],
                        |mut a, b| {
                            for (dst, src) in a.iter_mut().zip(b.iter()) {
                                dst.merge_from(src);
                            }
                            Ok(a)
                        },
                    )
            });
        }
    }

    // Path 1: Zero-replay queries (e.g. HANDS / BB_PER_100 / EV_BB_PER_100) using 64-block bulk reader.
    if !batch.needs_replay && !needs_dec_stack && live_segs.len() >= 2 {
        return stats_pool().install(|| {
            live_segs
                .par_iter()
                .try_fold(
                    || {
                        (
                            vec![A::default(); n_stats],
                            HandScratch::new(),
                            EvalState::new(batch),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                        )
                    },
                    |(mut accs, mut scratch, mut state, mut blk_buf, mut raw_chunk), &seg| -> Result<_> {
                        if poll_cancel(cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        if sidecar_mode != SidecarExecMode::FullReplay
                            && crate::decisions_sidecar::try_eval_pool_segment_from_sidecar(
                                seg,
                                batch,
                                sidecar_mode,
                                global_filter,
                                has_tombstones,
                                tombstoned,
                                pre_pf,
                                pre_board,
                                cancel_flag,
                                is_cancelled,
                                &mut state,
                                &mut accs,
                            )?
                        {
                            return Ok((accs, scratch, state, blk_buf, raw_chunk));
                        }
                        let hands = seg.hands();
                        if !apply_overlays && !batch.needs_hole_cards {
                            if let Some(hot) = seg.hand_seats_hot() {
                                let hot_pids = hot.player_ids();
                                let hot_pf = hot.preflop_flags();
                                let hot_packed = hot.packed();
                                let hot_fin = hot.fin();
                                let hot_rake = hot.rake_units_col();
                                let hot_splash = hot.splash_units_col();
                                let hot_bounty = hot.bounty_units_col();
                                let hot_u = hot.upload_ids_col();
                                for (h_idx, hand) in hands.iter().enumerate() {
                                    if (h_idx & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                                        return Err(StatsError::Cancelled);
                                    }
                                    if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                        continue;
                                    }
                                    if !global_filter.matches_hand_header(hand) {
                                        continue;
                                    }
                                    let range = hot.hand_seat_range(h_idx);
                                    for s in range {
                                        let uid_up = hot_u.map_or(hand.upload_id, |u| u[s]);
                                        if has_tombstones && tombstoned.contains(&uid_up) {
                                            continue;
                                        }
                                        let p = hot_packed[s];
                                        let f = hot_fin[s];
                                        let rec = PlayerHandRec {
                                            player_id: hot_pids[s],
                                            hand_uid: hand.hand_uid,
                                            hand_local_idx: h_idx as u32,
                                            upload_id: uid_up,
                                            starting_stack: f.starting_stack,
                                            bounty_units: hot_bounty.map_or(0, |b| b[s]),
                                            net_units: f.net_units,
                                            ev_net_units: f.ev_net_units,
                                            rake_units: hot_rake.map_or(0, |r| r[s]),
                                            splash_units: hot_splash.map_or(0, |sp| sp[s]),
                                            preflop_flags: hot_pf[s],
                                            seat_idx: p.seat_idx(),
                                            seat_no: 0,
                                            position: p.position(),
                                            hole_len: p.hole_len(),
                                            hole_cards: [0; 6],
                                            flop_hand_class: 0,
                                            turn_hand_class: 0,
                                            river_hand_class: 0,
                                            _pad: [0; 3],
                                        };
                                        if !global_filter.matches_hand(hand, &rec) {
                                            continue;
                                        }
                                        batch.eval_hand_into_fast(
                                            hand,
                                            &rec,
                                            &[],
                                            global_filter,
                                            &mut scratch,
                                            &mut state,
                                            &mut accs,
                                        );
                                    }
                                }
                                return Ok((accs, scratch, state, blk_buf, raw_chunk));
                            }
                        }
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
                                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                        continue;
                                    };
                                    if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                        continue;
                                    }
                                    let mut rec = raw_rec;
                                    if apply_overlays {
                                        if !global_filter.matches_hand_non_card(hand, &rec) {
                                            continue;
                                        }
                                        overlays.apply(&mut rec);
                                        if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                            continue;
                                        }
                                    } else if !global_filter.matches_hand(hand, &rec) {
                                        continue;
                                    }
                                    batch.eval_hand_into_fast(
                                        hand,
                                        &rec,
                                        &[],
                                        global_filter,
                                        &mut scratch,
                                        &mut state,
                                        &mut accs,
                                    );
                                }
                            },
                        )?;
                        if cancelled || poll_cancel(cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        Ok((accs, scratch, state, blk_buf, raw_chunk))
                    },
                )
                .map(|res| {
                    res.map(|(mut accs, _, mut state, _, _)| {
                        state.flush_group_opps_into(batch, &mut accs);
                        accs
                    })
                })
                .try_reduce(
                    || vec![A::default(); n_stats],
                    |mut a, b| {
                        for (dst, src) in a.iter_mut().zip(b.iter()) {
                            dst.merge_from(src);
                        }
                        Ok(a)
                    },
                )
        });
    }

    // Path 2: Selective pool queries (preflop flag / board / narrow position filter)
    if is_selective && live_segs.len() >= 2 {
        return stats_pool().install(|| {
            live_segs
                .par_iter()
                .try_fold(
                    || {
                        (
                            vec![A::default(); n_stats],
                            MultiSeatScratch::new(),
                            EvalState::new(batch),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                            Vec::<PlayerHandRec>::new(),
                        )
                    },
                    |(mut accs, mut multi, mut state, mut blk_buf, mut raw_chunk, mut matched),
                     &seg|
                     -> Result<_> {
                        if poll_cancel(cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        if sidecar_mode != SidecarExecMode::FullReplay
                            && crate::decisions_sidecar::try_eval_pool_segment_from_sidecar(
                                seg,
                                batch,
                                sidecar_mode,
                                global_filter,
                                has_tombstones,
                                tombstoned,
                                pre_pf,
                                pre_board,
                                cancel_flag,
                                is_cancelled,
                                &mut state,
                                &mut accs,
                            )?
                        {
                            return Ok((accs, multi, state, blk_buf, raw_chunk, matched));
                        }
                        let hands = seg.hands();
                        matched.clear();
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
                                    if pre_pf != 0 && (raw_rec.preflop_flags & pre_pf) != pre_pf {
                                        continue;
                                    }
                                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                        continue;
                                    };
                                    if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                        continue;
                                    }
                                    if hand.board_lens[0] < pre_board {
                                        continue;
                                    }
                                    if pre_pos_mask != 0
                                        && (pre_pos_mask
                                            & (1u16 << (canonical_hero_position(hand, &raw_rec) & 15)))
                                            == 0
                                    {
                                        continue;
                                    }
                                    let mut rec = raw_rec;
                                    if apply_overlays {
                                        if !global_filter.matches_hand_non_card(hand, &rec) {
                                            continue;
                                        }
                                        overlays.apply(&mut rec);
                                        if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                            continue;
                                        }
                                    } else if !global_filter.matches_hand(hand, &rec) {
                                        continue;
                                    }
                                    matched.push(rec);
                                }
                            },
                        )?;
                        if cancelled || poll_cancel(cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        if matched.is_empty() {
                            return Ok((accs, multi, state, blk_buf, raw_chunk, matched));
                        }
                        matched.sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
                        let mut ev_cursor = EventSuperchunkCursor::new(seg);
                        let mut i = 0usize;
                        while i < matched.len() {
                            if (i & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                                return Err(StatsError::Cancelled);
                            }
                            let hidx = matched[i].hand_local_idx;
                            let mut j = i + 1;
                            while j < matched.len() && matched[j].hand_local_idx == hidx {
                                j += 1;
                            }
                            let Some(hand) = hands.get(hidx as usize) else {
                                i = j;
                                continue;
                            };
                            let targets = &matched[i..j];
                            let any_needs_replay = targets
                                .iter()
                                .any(|rec| batch.hand_needs_replay_for_sink::<A>(hand, rec, global_filter));
                            let ev_slice = if any_needs_replay {
                                ev_cursor.read_hand(hand, hidx, || poll_cancel(cancel_flag, is_cancelled))?
                            } else {
                                &[]
                            };
                            eval_hand_targets_into_fast(
                                batch,
                                hand,
                                targets,
                                ev_slice,
                                global_filter,
                                replay_opts,
                                &mut multi,
                                &mut state,
                                &mut accs,
                            );
                            i = j;
                        }
                        Ok((accs, multi, state, blk_buf, raw_chunk, matched))
                    },
                )
                .map(|res| {
                    res.map(|(mut accs, _, mut state, _, _, _)| {
                        state.flush_group_opps_into(batch, &mut accs);
                        accs
                    })
                })
                .try_reduce(
                    || vec![A::default(); n_stats],
                    |mut a, b| {
                        for (dst, src) in a.iter_mut().zip(b.iter()) {
                            dst.merge_from(src);
                        }
                        Ok(a)
                    },
                )
        });
    }

    // Path 3: Full / broad pool query — partition into normal indexed segments vs huge/single/legacy segments.
    let mut normal_segs: Vec<&SegmentReader> = Vec::new();
    let mut fallback_segs: Vec<&SegmentReader> = Vec::new();
    for seg in live_segs {
        if seg.hand_players_index().is_some()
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

    let mut totals = vec![A::default(); n_stats];

    // Path 3A: Outer-parallel across normal indexed segments
    if !normal_segs.is_empty() {
        let part_accs = stats_pool().install(|| {
            normal_segs
                .par_iter()
                .try_fold(
                    || {
                        (
                            vec![A::default(); n_stats],
                            MultiSeatScratch::new(),
                            EvalState::new(batch),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                            Vec::<EventV2Rec>::new(),
                        )
                    },
                    |(
                        mut accs,
                        mut multi,
                        mut state,
                        mut blk_buf,
                        mut raw_chunk,
                        mut hand_order_players,
                        mut hand_counts,
                        mut overflow_recs,
                        mut ev_raw_buf,
                        mut ev_buf,
                    ),
                     &seg|
                     -> Result<_> {
                        if poll_cancel(cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        if sidecar_mode != SidecarExecMode::FullReplay
                            && crate::decisions_sidecar::try_eval_pool_segment_from_sidecar(
                                seg,
                                batch,
                                sidecar_mode,
                                global_filter,
                                has_tombstones,
                                tombstoned,
                                pre_pf,
                                pre_board,
                                cancel_flag,
                                is_cancelled,
                                &mut state,
                                &mut accs,
                            )?
                        {
                            return Ok((
                                accs,
                                multi,
                                state,
                                blk_buf,
                                raw_chunk,
                                hand_order_players,
                                hand_counts,
                                overflow_recs,
                                ev_raw_buf,
                                ev_buf,
                            ));
                        }
                        scan_one_pool_segment_superchunk(
                            seg,
                            batch,
                            global_filter,
                            &overlays,
                            has_tombstones,
                            tombstoned,
                            apply_overlays,
                            pre_pf,
                            pre_board,
                            pre_pos_mask,
                            replay_opts,
                            cancel_flag,
                            is_cancelled,
                            &mut multi,
                            &mut state,
                            &mut blk_buf,
                            &mut raw_chunk,
                            &mut hand_order_players,
                            &mut hand_counts,
                            &mut overflow_recs,
                            &mut ev_raw_buf,
                            &mut ev_buf,
                            &mut accs,
                        )?;
                        Ok((
                            accs,
                            multi,
                            state,
                            blk_buf,
                            raw_chunk,
                            hand_order_players,
                            hand_counts,
                            overflow_recs,
                            ev_raw_buf,
                            ev_buf,
                        ))
                    },
                )
                .map(|res| {
                    res.map(|(mut accs, _, mut state, _, _, _, _, _, _, _)| {
                        state.flush_group_opps_into(batch, &mut accs);
                        accs
                    })
                })
                .try_reduce(
                    || vec![A::default(); n_stats],
                    |mut a, b| {
                        for (dst, src) in a.iter_mut().zip(b.iter()) {
                            dst.merge_from(src);
                        }
                        Ok(a)
                    },
                )
        })?;
        for (dst, src) in totals.iter_mut().zip(part_accs.iter()) {
            dst.merge_from(src);
        }
    }

    // Path 3B: Single / huge / legacy segments — intra-segment parallel across block ranges
    if !fallback_segs.is_empty() {
        let mut players_buf_reuse: Vec<PlayerHandRec> = Vec::new();
        for seg in fallback_segs {
            if poll_cancel(cancel_flag, is_cancelled) {
                return Err(StatsError::Cancelled);
            }
            if sidecar_mode != SidecarExecMode::FullReplay {
                let mut state = EvalState::new(batch);
                let mut seg_accs = vec![A::default(); n_stats];
                if crate::decisions_sidecar::try_eval_pool_segment_from_sidecar(
                    seg,
                    batch,
                    sidecar_mode,
                    global_filter,
                    has_tombstones,
                    tombstoned,
                    pre_pf,
                    pre_board,
                    cancel_flag,
                    is_cancelled,
                    &mut state,
                    &mut seg_accs,
                )? {
                    state.flush_group_opps_into(batch, &mut seg_accs);
                    for (dst, src) in totals.iter_mut().zip(seg_accs.iter()) {
                        dst.merge_from(src);
                    }
                    continue;
                }
            }
            if let Some((hp_offsets, hp_positions)) = seg.hand_players_index() {
                let hands = seg.hands();
                let players_len =
                    seg.read_all_player_hands_into_cancellable(Some(cancel_flag), &mut players_buf_reuse)?;
                let players_buf = &players_buf_reuse[..players_len];
                let n_blocks = seg.event_block_count();
                if n_blocks == 0 || players_buf.is_empty() {
                    continue;
                }
                let seg_accs: Vec<A> = if !batch.needs_replay && !needs_dec_stack {
                    stats_pool().install(|| {
                        players_buf
                            .par_chunks(8_192)
                            .try_fold(
                                || {
                                    (
                                        vec![A::default(); n_stats],
                                        HandScratch::new(),
                                        EvalState::new(batch),
                                    )
                                },
                                |(mut accs, mut scratch, mut state), chunk| -> Result<_> {
                                    if poll_cancel(cancel_flag, is_cancelled) {
                                        return Err(StatsError::Cancelled);
                                    }
                                    for (idx_c, &raw_rec) in chunk.iter().enumerate() {
                                        if (idx_c & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                                            return Err(StatsError::Cancelled);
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
                                        let mut rec = raw_rec;
                                        if apply_overlays {
                                            if !global_filter.matches_hand_non_card(hand, &rec) {
                                                continue;
                                            }
                                            overlays.apply(&mut rec);
                                            if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                                continue;
                                            }
                                        } else if !global_filter.matches_hand(hand, &rec) {
                                            continue;
                                        }
                                        batch.eval_hand_into_fast(
                                            hand,
                                            &rec,
                                            &[],
                                            global_filter,
                                            &mut scratch,
                                            &mut state,
                                            &mut accs,
                                        );
                                    }
                                    Ok((accs, scratch, state))
                                },
                            )
                            .map(|res| {
                                res.map(|(mut accs, _, mut state)| {
                                    state.flush_group_opps_into(batch, &mut accs);
                                    accs
                                })
                            })
                            .try_reduce(
                                || vec![A::default(); n_stats],
                                |mut a, b| {
                                    for (dst, src) in a.iter_mut().zip(b.iter()) {
                                        dst.merge_from(src);
                                    }
                                    Ok(a)
                                },
                            )
                    })?
                } else {
                    let is_v2 = seg.is_v2();
                    let blk_starts: Vec<usize> = (0..n_blocks)
                        .step_by(POOL_EVENT_SUPERCHUNK_BLOCKS)
                        .collect();
                    stats_pool().install(|| {
                        blk_starts
                            .into_par_iter()
                            .try_fold(
                                || {
                                    (
                                        vec![A::default(); n_stats],
                                        MultiSeatScratch::new(),
                                        EvalState::new(batch),
                                        Vec::<u8>::new(),
                                        Vec::<EventV2Rec>::new(),
                                        Vec::<PlayerHandRec>::with_capacity(16),
                                    )
                                },
                                |(
                                    mut accs,
                                    mut multi,
                                    mut state,
                                    mut ev_raw_buf,
                                    mut ev_buf,
                                    mut targets,
                                ),
                                 super_start|
                                 -> Result<_> {
                                    if poll_cancel(cancel_flag, is_cancelled) {
                                        return Err(StatsError::Cancelled);
                                    }
                                    let max_end =
                                        (super_start + POOL_EVENT_SUPERCHUNK_BLOCKS).min(n_blocks);
                                    let (chunk_end, super_base_off, super_raw_len) = if is_v2 {
                                        if let Some((ce, base, raw_len)) = seg
                                            .read_event_superchunk_raw(
                                                super_start,
                                                max_end,
                                                &mut ev_raw_buf,
                                            )?
                                        {
                                            (ce, base, raw_len)
                                        } else {
                                            (max_end, 0, 0)
                                        }
                                    } else {
                                        (max_end, 0, 0)
                                    };
                                    for blk_idx in super_start..chunk_end {
                                        let Some((h_start, h_end)) =
                                            seg.event_block_hand_range(blk_idx)
                                        else {
                                            continue;
                                        };
                                        let mut blk_loaded = false;
                                        let mut base_ev_off = 0u64;
                                        let mut ev_len = 0usize;
                                        for hi in h_start..h_end {
                                            if (hi & 63) == 0 && poll_cancel(cancel_flag, is_cancelled)
                                            {
                                                return Err(StatsError::Cancelled);
                                            }
                                            let Some(hand) = hands.get(hi) else {
                                                continue;
                                            };
                                            if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                                continue;
                                            }
                                            if hand.board_lens[0] < pre_board {
                                                continue;
                                            }
                                            if !global_filter.matches_hand_header(hand) {
                                                continue;
                                            }
                                            let p_start = hp_offsets[hi] as usize;
                                            let p_end = hp_offsets[hi + 1] as usize;
                                            if p_start >= p_end {
                                                continue;
                                            }
                                            targets.clear();
                                            for &pos in &hp_positions[p_start..p_end] {
                                                let raw_rec = players_buf[pos as usize];
                                                if has_tombstones
                                                    && tombstoned.contains(&raw_rec.upload_id)
                                                {
                                                    continue;
                                                }
                                                if pre_pf != 0
                                                    && (raw_rec.preflop_flags & pre_pf) != pre_pf
                                                {
                                                    continue;
                                                }
                                                if pre_pos_mask != 0
                                                    && (pre_pos_mask
                                                        & (1u16
                                                            << (canonical_hero_position(
                                                                hand, &raw_rec,
                                                            ) & 15)))
                                                        == 0
                                                {
                                                    continue;
                                                }
                                                let mut rec = raw_rec;
                                                if apply_overlays {
                                                    if !global_filter.matches_hand_non_card(hand, &rec)
                                                    {
                                                        continue;
                                                    }
                                                    overlays.apply(&mut rec);
                                                    if global_filter.only_with_hole_cards
                                                        && rec.hole_len == 0
                                                    {
                                                        continue;
                                                    }
                                                } else if !global_filter.matches_hand(hand, &rec) {
                                                    continue;
                                                }
                                                targets.push(rec);
                                            }
                                            if targets.is_empty() {
                                                continue;
                                            }
                                            let any_needs_replay = targets.iter().any(|rec| {
                                                batch.hand_needs_replay_for_hand(
                                                    hand,
                                                    rec,
                                                    global_filter,
                                                )
                                            });
                                            let fallback_evs: Vec<EventV2Rec>;
                                            let ev_slice: &[EventV2Rec] =
                                                if !any_needs_replay || hand.event_count == 0 {
                                                    &[]
                                                } else if !is_v2 {
                                                    seg.hand_events(hand)
                                                } else {
                                                    if !blk_loaded {
                                                        let loaded = if super_raw_len > 0 {
                                                            seg.decompress_event_block_from_superchunk(
                                                                blk_idx,
                                                                super_base_off,
                                                                &ev_raw_buf[..super_raw_len],
                                                                &mut ev_buf,
                                                            )?
                                                        } else {
                                                            seg.read_event_block_into(
                                                                blk_idx,
                                                                &mut ev_buf,
                                                            )?
                                                        };
                                                        if let Some((_, _, boff, len)) = loaded {
                                                            base_ev_off = boff;
                                                            ev_len = len;
                                                        }
                                                        blk_loaded = true;
                                                    }
                                                    if let Some(s) = slice_block_events(
                                                        &ev_buf,
                                                        ev_len,
                                                        base_ev_off,
                                                        hand,
                                                    ) {
                                                        s
                                                    } else {
                                                        fallback_evs = seg.read_hand_events(hand)?;
                                                        &fallback_evs
                                                    }
                                                };
                                            eval_hand_targets_into_fast(
                                                batch,
                                                hand,
                                                &targets,
                                                ev_slice,
                                                global_filter,
                                                replay_opts,
                                                &mut multi,
                                                &mut state,
                                                &mut accs,
                                            );
                                        }
                                    }
                                    Ok((accs, multi, state, ev_raw_buf, ev_buf, targets))
                                },
                            )
                            .map(|res| {
                                res.map(|(mut accs, _, mut state, _, _, _)| {
                                    state.flush_group_opps_into(batch, &mut accs);
                                    accs
                                })
                            })
                            .try_reduce(
                                || vec![A::default(); n_stats],
                                |mut a, b| {
                                    for (dst, src) in a.iter_mut().zip(b.iter()) {
                                        dst.merge_from(src);
                                    }
                                    Ok(a)
                                },
                            )
                    })?
                };
                for (dst, src) in totals.iter_mut().zip(seg_accs.iter()) {
                    dst.merge_from(src);
                }
            } else {
                let mut scratch = HandScratch::new();
                let mut state = EvalState::new(batch);
                let hands = seg.hands();
                let mut legacy_cancelled = false;
                let mut idx_l = 0usize;
                seg.for_each_all_player_hands(|raw_rec| {
                    if legacy_cancelled {
                        return;
                    }
                    idx_l += 1;
                    if (idx_l & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                        legacy_cancelled = true;
                        return;
                    }
                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                        return;
                    }
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        return;
                    };
                    if apply_overlays {
                        if !global_filter.matches_hand_non_card(hand, &raw_rec) {
                            return;
                        }
                    } else if !global_filter.matches_hand(hand, &raw_rec) {
                        return;
                    }
                    let mut rec = raw_rec;
                    if apply_overlays {
                        overlays.apply(&mut rec);
                        if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                            return;
                        }
                    }
                    seg.with_hand_events(hand, |events| {
                        batch.eval_hand_into_fast(
                            hand,
                            &rec,
                            events,
                            global_filter,
                            &mut scratch,
                            &mut state,
                            &mut totals,
                        );
                    });
                });
                state.flush_group_opps_into(batch, &mut totals);
                if legacy_cancelled {
                    return Err(StatsError::Cancelled);
                }
            }
        }
    }

    Ok(totals)
}

pub struct StatEngine;

/// Precompiled, `Send + Sync` popup stat batch that can be cached across queries
/// (e.g. inside `pd-server`'s `PopupBatchCache`) to eliminate per-query VM compilation overhead.
pub struct PreparedPopupBatch {
    plain_defs: Vec<PlainStatDef>,
    expr_ids: Vec<String>,
    requested_ids: Vec<String>,
    need_extended: bool,
    batch: CompiledBatch,
}

impl StatEngine {
    /// Compute any mix of plain and expression stats for `subject` + `query`.
    pub fn compute(
        db: &Database,
        registry: &StatRegistry,
        subject: &Subject,
        query: &QueryFilter,
        stat_ids: &[&str],
    ) -> Result<HashMap<String, StatResult>> {
        Self::compute_cancellable(db, registry, subject, query, stat_ids, &|| false)
    }

    /// Compute any mix of plain and expression stats with cooperative segment-level cancellation.
    pub fn compute_cancellable<F>(
        db: &Database,
        registry: &StatRegistry,
        subject: &Subject,
        query: &QueryFilter,
        stat_ids: &[&str],
        is_cancelled: &F,
    ) -> Result<HashMap<String, StatResult>>
    where
        F: Fn() -> bool + Sync,
    {
        Self::compute_cancellable_with_cache(
            db,
            registry,
            subject,
            query,
            stat_ids,
            is_cancelled,
            None,
        )
    }

    /// Reuse immutable event slices across popup tabs. Always rerun subject, hand and decision filters.
    pub fn compute_cancellable_with_cache<F>(
        db: &Database,
        registry: &StatRegistry,
        subject: &Subject,
        query: &QueryFilter,
        stat_ids: &[&str],
        is_cancelled: &F,
        cache: Option<&PlayerEventCache>,
    ) -> Result<HashMap<String, StatResult>>
    where
        F: Fn() -> bool + Sync,
    {
        Self::compute_cancellable_with_cache_inner(
            db,
            registry,
            subject,
            query,
            stat_ids,
            is_cancelled,
            cache,
            true,
        )
    }

    /// Precompiled, immutable popup batch (`Send + Sync`) suitable for caching inside `pd-server`'s
    /// `PopupBatchCache` across repeated popup queries (avoids recompiling 400+ stats on every click).
    pub fn prepare_popup_batch(
        registry: &StatRegistry,
        stat_ids: &[&str],
    ) -> Result<PreparedPopupBatch> {
        let mut plain_ids_ordered: Vec<String> = Vec::new();
        let mut plain_seen: HashSet<String> = HashSet::new();
        let mut expr_ids: Vec<String> = Vec::new();
        let requested_ids: Vec<String> = stat_ids.iter().map(|s| (*s).to_string()).collect();

        for &sid in stat_ids {
            let def = registry
                .get(sid)
                .ok_or_else(|| StatsError::UnknownStat(sid.to_string()))?;
            match def {
                StatDef::Plain(p) => {
                    let k = p.id.to_ascii_lowercase();
                    if plain_seen.insert(k) {
                        plain_ids_ordered.push(p.id.clone());
                    }
                }
                StatDef::Expression(e) => {
                    expr_ids.push(e.id.clone());
                    for dep in registry.resolve_plain_dependencies(&e.id)? {
                        let k = dep.to_ascii_lowercase();
                        if plain_seen.insert(k) {
                            plain_ids_ordered.push(dep);
                        }
                    }
                }
            }
        }

        let plain_defs: Vec<PlainStatDef> = plain_ids_ordered
            .iter()
            .filter_map(|id| registry.get_plain(id).cloned())
            .collect();

        let mut min_max_street = 0u8;
        let mut visited_exprs = HashSet::new();
        for eid in &expr_ids {
            min_max_street =
                min_max_street.max(collect_expr_min_street(eid, registry, &mut visited_exprs));
        }

        let need_extended = min_max_street > 0 || {
            let mut v_ext = HashSet::new();
            expr_ids
                .iter()
                .any(|eid| collect_expr_needs_extended(eid, registry, &mut v_ext))
        };

        let batch = CompiledBatch::compile_with_min_street(&plain_defs, min_max_street);
        Ok(PreparedPopupBatch {
            plain_defs,
            expr_ids,
            requested_ids,
            need_extended,
            batch,
        })
    }

    /// Evaluate a precompiled `PreparedPopupBatch` (zero per-query VM compilation overhead).
    #[allow(clippy::too_many_arguments)]
    pub fn compute_prepared_popup_cancellable_with_cache<F>(
        db: &Database,
        registry: &StatRegistry,
        subject: &Subject,
        query: &QueryFilter,
        prepared: &PreparedPopupBatch,
        is_cancelled: &F,
        cache: Option<&PlayerEventCache>,
    ) -> Result<HashMap<String, StatResult>>
    where
        F: Fn() -> bool + Sync,
    {
        let plain_results_vec = if prepared.need_extended {
            Self::compute_compiled_batch_typed::<StatAccumulator, _>(
                db,
                subject,
                query,
                &prepared.plain_defs,
                &prepared.batch,
                is_cancelled,
                cache,
            )?
        } else {
            Self::compute_compiled_batch_typed::<CoreStatAcc, _>(
                db,
                subject,
                query,
                &prepared.plain_defs,
                &prepared.batch,
                is_cancelled,
                cache,
            )?
        };

        let mut all_results_ci: HashMap<String, StatResult> =
            HashMap::with_capacity(plain_results_vec.len() + prepared.expr_ids.len());
        for res in plain_results_vec {
            all_results_ci.insert(res.id.to_ascii_lowercase(), res);
        }

        let mut expr_cache: HashMap<String, Option<f64>> = HashMap::new();
        for eid in &prepared.expr_ids {
            let mut visiting = HashSet::new();
            let val = eval_expression_stat(
                eid,
                registry,
                &all_results_ci,
                &mut expr_cache,
                &mut visiting,
            )?;
            all_results_ci.insert(
                eid.to_ascii_lowercase(),
                StatResult::from_expression(eid.clone(), val),
            );
        }

        let mut out = HashMap::with_capacity(prepared.requested_ids.len());
        for sid in &prepared.requested_ids {
            if let Some(res) = all_results_ci.get(&sid.to_ascii_lowercase()) {
                out.insert(sid.clone(), res.clone());
            }
        }
        Ok(out)
    }

    /// Popup-optimized stat computation using 56-byte `CoreStatAcc` (single cache line) when no
    /// requested expression reads street-level EV, currency totals, or showdown case counters,
    /// transparently upgrading to full 152-byte `StatAccumulator` when any expression requires them.
    pub fn compute_popup_cancellable_with_cache<F>(
        db: &Database,
        registry: &StatRegistry,
        subject: &Subject,
        query: &QueryFilter,
        stat_ids: &[&str],
        is_cancelled: &F,
        cache: Option<&PlayerEventCache>,
    ) -> Result<HashMap<String, StatResult>>
    where
        F: Fn() -> bool + Sync,
    {
        Self::compute_cancellable_with_cache_inner(
            db,
            registry,
            subject,
            query,
            stat_ids,
            is_cancelled,
            cache,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_cancellable_with_cache_inner<F>(
        db: &Database,
        registry: &StatRegistry,
        subject: &Subject,
        query: &QueryFilter,
        stat_ids: &[&str],
        is_cancelled: &F,
        cache: Option<&PlayerEventCache>,
        require_extended: bool,
    ) -> Result<HashMap<String, StatResult>>
    where
        F: Fn() -> bool + Sync,
    {
        let mut plain_ids_ordered: Vec<String> = Vec::new();
        let mut plain_seen: HashSet<String> = HashSet::new();
        let mut expr_ids: Vec<String> = Vec::new();

        for &sid in stat_ids {
            let def = registry
                .get(sid)
                .ok_or_else(|| StatsError::UnknownStat(sid.to_string()))?;
            match def {
                StatDef::Plain(p) => {
                    let k = p.id.to_ascii_lowercase();
                    if plain_seen.insert(k) {
                        plain_ids_ordered.push(p.id.clone());
                    }
                }
                StatDef::Expression(e) => {
                    expr_ids.push(e.id.clone());
                    for dep in registry.resolve_plain_dependencies(&e.id)? {
                        let k = dep.to_ascii_lowercase();
                        if plain_seen.insert(k) {
                            plain_ids_ordered.push(dep);
                        }
                    }
                }
            }
        }

        let plain_defs: Vec<PlainStatDef> = plain_ids_ordered
            .iter()
            .filter_map(|id| registry.get_plain(id).cloned())
            .collect();

        let mut min_max_street = 0u8;
        let mut visited_exprs = HashSet::new();
        for eid in &expr_ids {
            min_max_street =
                min_max_street.max(collect_expr_min_street(eid, registry, &mut visited_exprs));
        }

        let need_extended = require_extended || min_max_street > 0 || {
            let mut v_ext = HashSet::new();
            expr_ids
                .iter()
                .any(|eid| collect_expr_needs_extended(eid, registry, &mut v_ext))
        };

        let plain_results_vec = if need_extended {
            Self::compute_plain_defs_typed::<StatAccumulator, _>(
                db,
                subject,
                query,
                &plain_defs,
                min_max_street,
                is_cancelled,
                cache,
            )?
        } else {
            Self::compute_plain_defs_typed::<CoreStatAcc, _>(
                db,
                subject,
                query,
                &plain_defs,
                min_max_street,
                is_cancelled,
                cache,
            )?
        };

        let mut all_results_ci: HashMap<String, StatResult> =
            HashMap::with_capacity(plain_results_vec.len() + expr_ids.len());
        for res in plain_results_vec {
            all_results_ci.insert(res.id.to_ascii_lowercase(), res);
        }

        let mut expr_cache: HashMap<String, Option<f64>> = HashMap::new();
        for eid in &expr_ids {
            let mut visiting = HashSet::new();
            let val = eval_expression_stat(
                eid,
                registry,
                &all_results_ci,
                &mut expr_cache,
                &mut visiting,
            )?;
            all_results_ci.insert(
                eid.to_ascii_lowercase(),
                StatResult::from_expression(eid.clone(), val),
            );
        }

        let mut out = HashMap::with_capacity(stat_ids.len());
        for &sid in stat_ids {
            if let Some(res) = all_results_ci.get(&sid.to_ascii_lowercase()) {
                out.insert(sid.to_string(), res.clone());
            }
        }
        Ok(out)
    }

    /// Compute an explicit list of `PlainStatDef`s directly in a single parallel pass.
    pub fn compute_plain_defs(
        db: &Database,
        subject: &Subject,
        query: &QueryFilter,
        defs: &[PlainStatDef],
    ) -> Result<Vec<StatResult>> {
        Self::compute_plain_defs_typed::<StatAccumulator, _>(
            db,
            subject,
            query,
            defs,
            0,
            &|| false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_plain_defs_typed<A: StatAccSink, F: Fn() -> bool + Sync>(
        db: &Database,
        subject: &Subject,
        query: &QueryFilter,
        defs: &[PlainStatDef],
        min_max_street: u8,
        is_cancelled: &F,
        cache: Option<&PlayerEventCache>,
    ) -> Result<Vec<StatResult>> {
        if defs.is_empty() {
            return Ok(Vec::new());
        }
        if is_cancelled() {
            return Err(StatsError::Cancelled);
        }
        let batch = CompiledBatch::compile_with_min_street(defs, min_max_street);
        Self::compute_compiled_batch_typed::<A, _>(
            db,
            subject,
            query,
            defs,
            &batch,
            is_cancelled,
            cache,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_compiled_batch_typed<A: StatAccSink, F: Fn() -> bool + Sync>(
        db: &Database,
        subject: &Subject,
        query: &QueryFilter,
        defs: &[PlainStatDef],
        batch: &CompiledBatch,
        is_cancelled: &F,
        cache: Option<&PlayerEventCache>,
    ) -> Result<Vec<StatResult>> {
        if defs.is_empty() {
            return Ok(Vec::new());
        }
        if is_cancelled() {
            return Err(StatsError::Cancelled);
        }
        let replay_cache = match subject {
            Subject::SinglePlayer(pid) => cache.map(|c| (c, *pid)),
            _ => None,
        };
        let global_filter = query.compile(subject);
        let tombstoned = load_tombstoned_set(db)?;
        let has_tombstones = !tombstoned.is_empty();
        let apply_overlays =
            db_has_live_overlays(db) && (query.only_with_hole_cards || batch.needs_hole_cards);
        let needs_dec_stack =
            global_filter.has_decision_stack_filter() || batch.any_per_stat_dec_stack_filter;
        let cancel_flag = AtomicBool::new(false);
        let n_stats = defs.len();
        let sidecar_mode = batch.sidecar_mode::<A>(&global_filter, apply_overlays);
        let pre_pf: u64 = if batch.hand_hot.is_empty() && !needs_dec_stack {
            batch.replay_req_pf_flags
        } else {
            0
        };
        let pre_board: u8 = if batch.hand_hot.is_empty() && !needs_dec_stack {
            batch.replay_min_board_len
        } else {
            0
        };

        let split_block_ranges =
            |seg: &SegmentReader, recs: &[PlayerHandRec], target: usize| -> Vec<(usize, usize)> {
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
                ranges
            };

        let totals: Vec<A> = match subject.explicit_members() {
            Some(members) => {
                if members.is_empty() {
                    vec![A::default(); n_stats]
                } else {
                    let segments = db.segments();
                    let overlays = db.card_overlay_view();
                    let seg_groups = collect_seg_groups_from_slice(
                        segments,
                        &members,
                        &global_filter,
                        has_tombstones,
                        &tombstoned,
                    );

                    if seg_groups.is_empty() {
                        vec![A::default(); n_stats]
                    } else if seg_groups.len() <= 8
                        && !(sidecar_mode != SidecarExecMode::FullReplay
                            && crate::decisions_sidecar::has_sidecar_files_for_mode::<A>(
                                seg_groups[0].0,
                                sidecar_mode,
                            ))
                    {
                        let mut totals = vec![A::default(); n_stats];
                        for (seg, seg_members) in seg_groups {
                            if poll_cancel(&cancel_flag, is_cancelled) {
                                return Err(StatsError::Cancelled);
                            }
                            let hands = seg.hands();
                            let mut recs = seg.read_multi_player_hands_ephemeral_cancellable(
                                &seg_members,
                                pre_pf,
                                true,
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
                                    if hand.board_lens[0] < pre_board {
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
                                    if apply_overlays {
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
                            if seg_members.len() > 1 {
                                recs.sort_unstable_by_key(|r| {
                                    (r.hand_local_idx, r.player_id, r.seat_idx)
                                });
                                recs.dedup_by_key(|r| (r.hand_local_idx, r.player_id, r.seat_idx));
                            }
                            if recs.len() >= 1_024 {
                                let target = (recs.len() / 64).clamp(256, 4_096);
                                let ranges = split_block_ranges(seg, &recs, target);
                                let seg_accs = stats_pool().install(|| {
                                    ranges
                                        .into_par_iter()
                                        .try_fold(
                                            || {
                                                (
                                                    vec![A::default(); n_stats],
                                                    HandScratch::new(),
                                                    EvalState::new(&batch),
                                                    Vec::<EventV2Rec>::new(),
                                                )
                                            },
                                            |(mut accs, mut scratch, mut state, mut ev_buf),
                                             (rs, re)|
                                             -> Result<_> {
                                                if poll_cancel(&cancel_flag, is_cancelled) {
                                                    return Err(StatsError::Cancelled);
                                                }
                                                if sidecar_mode != SidecarExecMode::FullReplay
                                                    && crate::decisions_sidecar::try_eval_explicit_recs_from_sidecar(
                                                        seg,
                                                        &recs[rs..re],
                                                        &batch,
                                                        sidecar_mode,
                                                        &global_filter,
                                                        &cancel_flag,
                                                        is_cancelled,
                                                        &mut state,
                                                        &mut accs,
                                                    )?
                                                {
                                                    return Ok((accs, scratch, state, ev_buf));
                                                }
                                                let mut cursor =
                                                    EventCursor::new(seg, &mut ev_buf, replay_cache);
                                                for (idx_r, &raw_rec) in recs[rs..re].iter().enumerate() {
                                                    if (idx_r & 63) == 0
                                                        && poll_cancel(&cancel_flag, is_cancelled)
                                                    {
                                                        return Err(StatsError::Cancelled);
                                                    }
                                                    let Some(hand) =
                                                        hands.get(raw_rec.hand_local_idx as usize)
                                                    else {
                                                        continue;
                                                    };
                                                    let mut rec = raw_rec;
                                                    if apply_overlays {
                                                        overlays.apply(&mut rec);
                                                        if global_filter.only_with_hole_cards
                                                            && rec.hole_len == 0
                                                        {
                                                            continue;
                                                        }
                                                    }
                                                    let ev_slice = if batch
                                                        .hand_needs_replay_for_sink::<A>(
                                                            hand,
                                                            &rec,
                                                            &global_filter,
                                                        )
                                                    {
                                                        cursor.read(raw_rec.hand_local_idx, || {
                                                            poll_cancel(&cancel_flag, is_cancelled)
                                                        })?
                                                    } else {
                                                        &[]
                                                    };
                                                    batch.eval_hand_into_fast(
                                                        hand,
                                                        &rec,
                                                        ev_slice,
                                                        &global_filter,
                                                        &mut scratch,
                                                        &mut state,
                                                        &mut accs,
                                                    );
                                                }
                                                Ok((accs, scratch, state, ev_buf))
                                            },
                                        )
                                        .map(|res| {
                                            res.map(|(mut accs, _, mut state, _)| {
                                                state.flush_group_opps_into(&batch, &mut accs);
                                                accs
                                            })
                                        })
                                        .try_reduce(
                                            || vec![A::default(); n_stats],
                                            |mut a, b| {
                                                for (dst, src) in a.iter_mut().zip(b.iter()) {
                                                    dst.merge_from(src);
                                                }
                                                Ok(a)
                                            },
                                        )
                                })?;
                                for (dst, src) in totals.iter_mut().zip(seg_accs.iter()) {
                                    dst.merge_from(src);
                                }
                            } else {
                                let mut state = EvalState::new(&batch);
                                let used = if sidecar_mode != SidecarExecMode::FullReplay {
                                    crate::decisions_sidecar::try_eval_explicit_recs_from_sidecar(
                                        seg,
                                        &recs,
                                        &batch,
                                        sidecar_mode,
                                        &global_filter,
                                        &cancel_flag,
                                        is_cancelled,
                                        &mut state,
                                        &mut totals,
                                    )?
                                } else {
                                    false
                                };
                                if !used {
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
                                        if apply_overlays {
                                            overlays.apply(&mut rec);
                                            if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                                continue;
                                            }
                                        }
                                        let ev_slice = if batch.hand_needs_replay_for_sink::<A>(
                                            hand,
                                            &rec,
                                            &global_filter,
                                        ) {
                                            cursor.read(raw_rec.hand_local_idx, || {
                                                poll_cancel(&cancel_flag, is_cancelled)
                                            })?
                                        } else {
                                            &[]
                                        };
                                        batch.eval_hand_into_fast(
                                            hand,
                                            &rec,
                                            ev_slice,
                                            &global_filter,
                                            &mut scratch,
                                            &mut state,
                                            &mut totals,
                                        );
                                    }
                                }
                                state.flush_group_opps_into(&batch, &mut totals);
                            }
                        }
                        totals
                    } else if sidecar_mode != SidecarExecMode::FullReplay
                        && seg_groups.len() < stats_pool().current_num_threads() * 2
                        && crate::decisions_sidecar::has_sidecar_files_for_mode::<A>(
                            seg_groups[0].0,
                            sidecar_mode,
                        )
                    {
                        // Sub-segment 8,192-rec work-stealing chunks for SinglePlayer/Alias/Cohort
                        // when seg_groups.len() < 2*cores (eliminates 17-seg E-core straggler tail on B09_mega7000!).
                        let seg_recs_and_sc: Vec<(
                            &SegmentReader,
                            Vec<PlayerHandRec>,
                            Option<crate::decisions_sidecar::SegmentDecisionsSidecar>,
                        )> = stats_pool().install(|| {
                            seg_groups
                                .into_par_iter()
                                .map(|(seg, seg_members)| -> Result<_> {
                                    if poll_cancel(&cancel_flag, is_cancelled) {
                                        return Err(StatsError::Cancelled);
                                    }
                                    let hands = seg.hands();
                                    let mut recs = seg.read_multi_player_hands_ephemeral_cancellable(
                                        &seg_members,
                                        pre_pf,
                                        false,
                                        Some(&cancel_flag),
                                        |raw_rec, min_ts, max_ts| {
                                            if has_tombstones
                                                && tombstoned.contains(&raw_rec.upload_id)
                                            {
                                                return false;
                                            }
                                            let Some(hand) =
                                                hands.get(raw_rec.hand_local_idx as usize)
                                            else {
                                                return false;
                                            };
                                            if hand.board_lens[0] < pre_board {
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
                                            if apply_overlays {
                                                if !global_filter
                                                    .matches_hand_non_card(hand, raw_rec)
                                                {
                                                    return false;
                                                }
                                            } else if !global_filter.matches_hand(hand, raw_rec) {
                                                return false;
                                            }
                                            true
                                        },
                                    )?;
                                    if seg_members.len() > 1 {
                                        recs.sort_unstable_by_key(|r| {
                                            (r.hand_local_idx, r.player_id, r.seat_idx)
                                        });
                                        recs.dedup_by_key(|r| {
                                            (r.hand_local_idx, r.player_id, r.seat_idx)
                                        });
                                    }
                                    let sc = if recs.is_empty() {
                                        None
                                    } else {
                                        crate::decisions_sidecar::open_sidecar_for_segment::<A>(
                                            seg,
                                            sidecar_mode,
                                            global_filter.has_any_stack_filter,
                                            false,
                                        )
                                    };
                                    Ok((seg, recs, sc))
                                })
                                .collect::<Result<Vec<_>>>()
                        })?;
                        const EXPLICIT_SIDECAR_CHUNK_RECS: usize = 4_096;
                        let mut tasks: Vec<(usize, usize, usize)> =
                            Vec::with_capacity(seg_recs_and_sc.len() * 16);
                        for (si, (_, recs, sc)) in seg_recs_and_sc.iter().enumerate() {
                            if recs.is_empty() {
                                continue;
                            }
                            if sc.is_some() && recs.len() > EXPLICIT_SIDECAR_CHUNK_RECS {
                                let mut rs = 0usize;
                                while rs < recs.len() {
                                    let re = (rs + EXPLICIT_SIDECAR_CHUNK_RECS).min(recs.len());
                                    tasks.push((si, rs, re));
                                    rs = re;
                                }
                            } else {
                                tasks.push((si, 0, recs.len()));
                            }
                        }
                        if tasks.is_empty() {
                            vec![A::default(); n_stats]
                        } else {
                            let next_task = std::sync::atomic::AtomicUsize::new(0);
                            let n_workers = stats_pool()
                                .current_num_threads()
                                .min(tasks.len())
                                .max(1);
                            stats_pool().install(|| {
                                (0..n_workers)
                                    .into_par_iter()
                                    .map(|_| -> Result<Vec<A>> {
                                        let mut accs = vec![A::default(); n_stats];
                                        let mut scratch = HandScratch::new();
                                        let mut no_rep_sc = HandScratch::new();
                                        let mut state = EvalState::new(&batch);
                                        let mut ev_buf = Vec::<EventV2Rec>::new();
                                        loop {
                                            let tid = next_task.fetch_add(1, Ordering::Relaxed);
                                            if tid >= tasks.len() {
                                                break;
                                            }
                                            if poll_cancel(&cancel_flag, is_cancelled) {
                                                return Err(StatsError::Cancelled);
                                            }
                                            let (si, rs, re) = tasks[tid];
                                            let (seg, ref recs, ref sc_opt) = seg_recs_and_sc[si];
                                            if let Some(sc) = sc_opt {
                                                crate::decisions_sidecar::eval_explicit_recs_slice_with_sidecar(
                                                    seg,
                                                    sc,
                                                    &recs[rs..re],
                                                    &batch,
                                                    sidecar_mode,
                                                    &global_filter,
                                                    &cancel_flag,
                                                    is_cancelled,
                                                    &mut state,
                                                    &mut scratch,
                                                    &mut no_rep_sc,
                                                    &mut accs,
                                                )?;
                                            } else {
                                                let hands = seg.hands();
                                                let mut cursor = EventCursor::new(
                                                    seg,
                                                    &mut ev_buf,
                                                    replay_cache,
                                                );
                                                for (idx_r, &raw_rec) in
                                                    recs[rs..re].iter().enumerate()
                                                {
                                                    if (idx_r & 63) == 0
                                                        && poll_cancel(&cancel_flag, is_cancelled)
                                                    {
                                                        return Err(StatsError::Cancelled);
                                                    }
                                                    let Some(hand) =
                                                        hands.get(raw_rec.hand_local_idx as usize)
                                                    else {
                                                        continue;
                                                    };
                                                    let mut rec = raw_rec;
                                                    if apply_overlays {
                                                        overlays.apply(&mut rec);
                                                        if global_filter.only_with_hole_cards
                                                            && rec.hole_len == 0
                                                        {
                                                            continue;
                                                        }
                                                    }
                                                    let ev_slice = if batch
                                                        .hand_needs_replay_for_hand(
                                                            hand,
                                                            &rec,
                                                            &global_filter,
                                                        )
                                                    {
                                                        cursor.read(raw_rec.hand_local_idx, || {
                                                            poll_cancel(&cancel_flag, is_cancelled)
                                                        })?
                                                    } else {
                                                        &[]
                                                    };
                                                    batch.eval_hand_into_fast(
                                                        hand,
                                                        &rec,
                                                        ev_slice,
                                                        &global_filter,
                                                        &mut scratch,
                                                        &mut state,
                                                        &mut accs,
                                                    );
                                                }
                                            }
                                        }
                                        state.flush_group_opps_into(&batch, &mut accs);
                                        Ok(accs)
                                    })
                                    .try_reduce(
                                        || vec![A::default(); n_stats],
                                        |mut a, b| {
                                            for (dst, src) in a.iter_mut().zip(b.iter()) {
                                                dst.merge_from(src);
                                            }
                                            Ok(a)
                                        },
                                    )
                            })?
                        }
                    } else {
                        stats_pool().install(|| {
                            seg_groups
                                .into_par_iter()
                                .try_fold(
                                    || {
                                        (
                                            vec![A::default(); n_stats],
                                            HandScratch::new(),
                                            EvalState::new(&batch),
                                            Vec::<EventV2Rec>::new(),
                                        )
                                    },
                                    |(mut accs, mut scratch, mut state, mut ev_buf),
                                     (seg, seg_members)|
                                     -> Result<_> {
                                        if poll_cancel(&cancel_flag, is_cancelled) {
                                            return Err(StatsError::Cancelled);
                                        }
                                        let hands = seg.hands();
                                        let mut recs = seg.read_multi_player_hands_ephemeral_cancellable(
                                            &seg_members,
                                            pre_pf,
                                            false,
                                            Some(&cancel_flag),
                                            |raw_rec, min_ts, max_ts| {
                                                if has_tombstones
                                                    && tombstoned.contains(&raw_rec.upload_id)
                                                {
                                                    return false;
                                                }
                                                let Some(hand) =
                                                    hands.get(raw_rec.hand_local_idx as usize)
                                                else {
                                                    return false;
                                                };
                                                if hand.board_lens[0] < pre_board {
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
                                                if apply_overlays {
                                                    if !global_filter
                                                        .matches_hand_non_card(hand, raw_rec)
                                                    {
                                                        return false;
                                                    }
                                                } else if !global_filter.matches_hand(hand, raw_rec) {
                                                    return false;
                                                }
                                                true
                                            },
                                        )?;
                                        if seg_members.len() > 1 {
                                            recs.sort_unstable_by_key(|r| {
                                                (r.hand_local_idx, r.player_id, r.seat_idx)
                                            });
                                            recs.dedup_by_key(|r| {
                                                (r.hand_local_idx, r.player_id, r.seat_idx)
                                            });
                                        }
                                        if sidecar_mode != SidecarExecMode::FullReplay
                                            && crate::decisions_sidecar::try_eval_explicit_recs_from_sidecar(
                                                seg,
                                                &recs,
                                                &batch,
                                                sidecar_mode,
                                                &global_filter,
                                                &cancel_flag,
                                                is_cancelled,
                                                &mut state,
                                                &mut accs,
                                            )?
                                        {
                                            return Ok((accs, scratch, state, ev_buf));
                                        }
                                        let mut cursor =
                                            EventCursor::new(seg, &mut ev_buf, replay_cache);
                                        for (idx_r, raw_rec) in recs.into_iter().enumerate() {
                                            if (idx_r & 63) == 0
                                                && poll_cancel(&cancel_flag, is_cancelled)
                                            {
                                                return Err(StatsError::Cancelled);
                                            }
                                            let Some(hand) =
                                                hands.get(raw_rec.hand_local_idx as usize)
                                            else {
                                                continue;
                                            };
                                            let mut rec = raw_rec;
                                            if apply_overlays {
                                                overlays.apply(&mut rec);
                                                if global_filter.only_with_hole_cards
                                                    && rec.hole_len == 0
                                                {
                                                    continue;
                                                }
                                            }
                                            let ev_slice = if batch.hand_needs_replay_for_hand(
                                                hand,
                                                &rec,
                                                &global_filter,
                                            ) {
                                                cursor.read(raw_rec.hand_local_idx, || {
                                                    poll_cancel(&cancel_flag, is_cancelled)
                                                })?
                                            } else {
                                                &[]
                                            };
                                            batch.eval_hand_into_fast(
                                                hand,
                                                &rec,
                                                ev_slice,
                                                &global_filter,
                                                &mut scratch,
                                                &mut state,
                                                &mut accs,
                                            );
                                        }
                                        Ok((accs, scratch, state, ev_buf))
                                    },
                                )
                                .map(|res| {
                                    res.map(|(mut accs, _, mut state, _)| {
                                        state.flush_group_opps_into(&batch, &mut accs);
                                        accs
                                    })
                                })
                                .try_reduce(
                                    || vec![A::default(); n_stats],
                                    |mut a, b| {
                                        for (dst, src) in a.iter_mut().zip(b.iter()) {
                                            dst.merge_from(src);
                                        }
                                        Ok(a)
                                    },
                                )
                        })?
                    }
                }
            }
            None => scan_pool_segments::<A, _>(
                db,
                &batch,
                &global_filter,
                has_tombstones,
                &tombstoned,
                apply_overlays,
                needs_dec_stack,
                pre_pf,
                pre_board,
                &cancel_flag,
                is_cancelled,
            )?,
        };

        Ok(totals
            .into_iter()
            .zip(defs.iter())
            .map(|(acc, def)| acc.into_stat_result(def))
            .collect())
    }

    /// Compute any mix of plain and expression stats for EVERY eligible player in a single
    /// bounded-RAM outer-parallel multi-seat scan over `db`.
    pub fn compute_per_player(
        db: &Database,
        registry: &StatRegistry,
        query: &QueryFilter,
        stat_ids: &[&str],
        min_hands: u64,
        only_player_ids: Option<&HashSet<u64>>,
    ) -> Result<HashMap<u64, HashMap<String, StatResult>>> {
        Self::compute_per_player_cancellable(
            db,
            registry,
            query,
            stat_ids,
            min_hands,
            only_player_ids,
            &|| false,
        )
    }

    /// Re-architected outer-parallel multi-seat + superchunk + dense-slab `compute_per_player_cancellable`.
    pub fn compute_per_player_cancellable<F>(
        db: &Database,
        registry: &StatRegistry,
        query: &QueryFilter,
        stat_ids: &[&str],
        min_hands: u64,
        only_player_ids: Option<&HashSet<u64>>,
        is_cancelled: &F,
    ) -> Result<HashMap<u64, HashMap<String, StatResult>>>
    where
        F: Fn() -> bool + Sync,
    {
        if stat_ids.is_empty() {
            return Ok(HashMap::new());
        }
        if is_cancelled() {
            return Err(StatsError::Cancelled);
        }

        let mut plain_ids_ordered: Vec<String> = Vec::new();
        let mut plain_seen: HashSet<String> = HashSet::new();
        let mut expr_ids: Vec<String> = Vec::new();

        for &sid in stat_ids {
            let def = registry
                .get(sid)
                .ok_or_else(|| StatsError::UnknownStat(sid.to_string()))?;
            match def {
                StatDef::Plain(p) => {
                    let k = p.id.to_ascii_lowercase();
                    if plain_seen.insert(k) {
                        plain_ids_ordered.push(p.id.clone());
                    }
                }
                StatDef::Expression(e) => {
                    expr_ids.push(e.id.clone());
                    for dep in registry.resolve_plain_dependencies(&e.id)? {
                        let k = dep.to_ascii_lowercase();
                        if plain_seen.insert(k) {
                            plain_ids_ordered.push(dep);
                        }
                    }
                }
            }
        }

        let plain_defs: Vec<PlainStatDef> = plain_ids_ordered
            .iter()
            .filter_map(|id| registry.get_plain(id).cloned())
            .collect();

        let mut min_max_street = 0u8;
        let mut visited_exprs = HashSet::new();
        for eid in &expr_ids {
            min_max_street =
                min_max_street.max(collect_expr_min_street(eid, registry, &mut visited_exprs));
        }

        let use_summary_min_hands = min_hands > 0
            && !db.is_summary_dirty()
            && db.count_player_summaries().unwrap_or(0) > 0;
        let eligible_set: Option<HashSet<u64>> = if let Some(explicit) = only_player_ids {
            if use_summary_min_hands {
                let by_min: HashSet<u64> = db
                    .list_player_ids_by_min_hands(min_hands)?
                    .into_iter()
                    .collect();
                Some(
                    explicit
                        .iter()
                        .copied()
                        .filter(|id| by_min.contains(id))
                        .collect(),
                )
            } else {
                Some(explicit.clone())
            }
        } else if use_summary_min_hands {
            Some(
                db.list_player_ids_by_min_hands(min_hands)?
                    .into_iter()
                    .collect(),
            )
        } else {
            None
        };

        if eligible_set.as_ref().is_some_and(HashSet::is_empty) {
            return Ok(HashMap::new());
        }
        let eligible = EligibleFilter::from_option(eligible_set);

        let batch = CompiledBatch::compile_with_min_street(&plain_defs, min_max_street);
        let global_filter = query.compile(&Subject::AllPlayers);
        let tombstoned = load_tombstoned_set(db)?;
        let has_tombstones = !tombstoned.is_empty();
        let apply_overlays =
            db_has_live_overlays(db) && (query.only_with_hole_cards || batch.needs_hole_cards);
        let needs_dec_stack =
            global_filter.has_decision_stack_filter() || batch.any_per_stat_dec_stack_filter;
        let cancel_flag = AtomicBool::new(false);
        let n_stats = plain_defs.len();
        let pre_pf: u64 = if batch.hand_hot.is_empty() && !needs_dec_stack {
            batch.replay_req_pf_flags
        } else {
            0
        };
        let pre_board: u8 = if batch.hand_hot.is_empty() && !needs_dec_stack {
            batch.replay_min_board_len
        } else {
            0
        };

        let entries: Vec<(u64, Vec<StatAccumulator>)> = if n_stats == 0 {
            Vec::new()
        } else {
            let overlays = db.card_overlay_view();
            let replay_opts = batch.replay_opts_for_filter(&global_filter);
            let live_segs: Vec<&SegmentReader> = db
                .segments()
                .iter()
                .filter(|seg| {
                    let hdr = seg.header();
                    if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                        return false;
                    }
                    global_filter.segment_may_match(hdr)
                })
                .collect();

            let max_pid = db_max_player_id_fast(db);
            let n_threads = stats_pool().current_num_threads();
            let per_thread_budget = dense_slab_budget_per_thread(n_threads);
            let dense_bytes = max_pid
                .saturating_add(1)
                .saturating_mul(n_stats)
                .saturating_mul(std::mem::size_of::<StatAccumulator>());
            let use_dense = max_pid > 0 && dense_bytes <= per_thread_budget;

            let sidecar_mode = batch.sidecar_mode::<StatAccumulator>(&global_filter, apply_overlays);

            let chunked_sidecar = if sidecar_mode != SidecarExecMode::FullReplay
                && !live_segs.is_empty()
                && live_segs.len() < n_threads * 2
                && crate::decisions_sidecar::has_sidecar_files_for_mode::<StatAccumulator>(
                    live_segs[0],
                    sidecar_mode,
                ) {
                let opened: Vec<Option<crate::decisions_sidecar::SegmentDecisionsSidecar>> =
                    live_segs
                        .iter()
                        .map(|&seg| {
                            crate::decisions_sidecar::open_sidecar_for_segment::<StatAccumulator>(
                                seg,
                                sidecar_mode,
                                global_filter.has_any_stack_filter,
                                has_tombstones,
                            )
                        })
                        .collect();
                if opened.iter().all(Option::is_some) {
                    const PP_SIDECAR_CHUNK_HANDS: usize = 8_192;
                    let mut tasks: Vec<(usize, usize, usize)> =
                        Vec::with_capacity(live_segs.len() * 8);
                    for (si, &seg) in live_segs.iter().enumerate() {
                        let n_h = seg.hands().len();
                        let mut hs = 0usize;
                        while hs < n_h {
                            let he = (hs + PP_SIDECAR_CHUNK_HANDS).min(n_h);
                            tasks.push((si, hs, he));
                            hs = he;
                        }
                    }
                    if tasks.is_empty() {
                        Some(PlayerAccSink::new(use_dense, max_pid, n_stats))
                    } else {
                        let next_task = std::sync::atomic::AtomicUsize::new(0);
                        let n_workers = stats_pool()
                            .current_num_threads()
                            .min(tasks.len())
                            .max(1);
                        Some(stats_pool().install(|| {
                            (0..n_workers)
                                .into_par_iter()
                                .map(|_| -> Result<PlayerAccSink> {
                                    let mut sink =
                                        PlayerAccSink::new(use_dense, max_pid, n_stats);
                                    let mut state = EvalState::new(&batch);
                                    let mut hand_sc = HandScratch::new();
                                    let mut no_rep_sc = HandScratch::new();
                                    loop {
                                        let tid = next_task.fetch_add(1, Ordering::Relaxed);
                                        if tid >= tasks.len() {
                                            break;
                                        }
                                        if poll_cancel(&cancel_flag, is_cancelled) {
                                            return Err(StatsError::Cancelled);
                                        }
                                        let (si, hs, he) = tasks[tid];
                                        let seg = live_segs[si];
                                        let sc = opened[si].as_ref().unwrap();
                                        crate::decisions_sidecar::eval_per_player_segment_range_with_sidecar::<
                                            StatAccumulator,
                                            _,
                                            _,
                                        >(
                                            seg,
                                            sc,
                                            hs,
                                            he,
                                            &batch,
                                            sidecar_mode,
                                            &global_filter,
                                            &eligible,
                                            has_tombstones,
                                            &tombstoned,
                                            pre_pf,
                                            pre_board,
                                            &cancel_flag,
                                            is_cancelled,
                                            &mut state,
                                            &mut hand_sc,
                                            &mut no_rep_sc,
                                            &mut sink,
                                        )?;
                                    }
                                    Ok(sink)
                                })
                                .try_reduce(
                                    || PlayerAccSink::new(use_dense, max_pid, n_stats),
                                    |mut a, b| {
                                        a.merge_from(&b);
                                        Ok(a)
                                    },
                                )
                        })?)
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let merged = if let Some(m) = chunked_sidecar {
                m
            } else {
                stats_pool().install(|| {
                live_segs
                    .par_iter()
                    .try_fold(
                        || {
                            (
                                PlayerAccSink::new(use_dense, max_pid, n_stats),
                                MultiSeatScratch::new(),
                                EvalState::new(&batch),
                                Vec::<PlayerHandRec>::new(),
                                Vec::<u8>::new(),
                                Vec::<PlayerHandRec>::new(),
                                Vec::<u8>::new(),
                                Vec::<PlayerHandRec>::new(),
                                Vec::<u8>::new(),
                                Vec::<EventV2Rec>::new(),
                            )
                        },
                        |(
                            mut sink,
                            mut multi,
                            mut state,
                            mut blk_buf,
                            mut raw_chunk,
                            mut hand_order_players,
                            mut hand_counts,
                            mut overflow_recs,
                            mut ev_raw_buf,
                            mut ev_buf,
                        ),
                         &seg|
                         -> Result<_> {
                            if poll_cancel(&cancel_flag, is_cancelled) {
                                return Err(StatsError::Cancelled);
                            }
                            if sidecar_mode != SidecarExecMode::FullReplay
                                && crate::decisions_sidecar::try_eval_per_player_segment_from_sidecar::<
                                    StatAccumulator,
                                    _,
                                    _,
                                >(
                                    seg,
                                    &batch,
                                    sidecar_mode,
                                    &global_filter,
                                    &eligible,
                                    has_tombstones,
                                    &tombstoned,
                                    pre_pf,
                                    pre_board,
                                    &cancel_flag,
                                    is_cancelled,
                                    &mut state,
                                    &mut sink,
                                )?
                            {
                                return Ok((
                                    sink,
                                    multi,
                                    state,
                                    blk_buf,
                                    raw_chunk,
                                    hand_order_players,
                                    hand_counts,
                                    overflow_recs,
                                    ev_raw_buf,
                                    ev_buf,
                                ));
                            }

                            let hands = seg.hands();
                            let n_hands = hands.len();
                            if !batch.needs_replay && !needs_dec_stack {
                                let mut cancelled = false;
                                seg.for_each_player_block_bulk_cancellable(
                                    Some(&cancel_flag),
                                    &mut blk_buf,
                                    &mut raw_chunk,
                                    |blk| {
                                        if cancelled || poll_cancel(&cancel_flag, is_cancelled) {
                                            cancelled = true;
                                            return;
                                        }
                                        for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                            if (idx_b & 63) == 0
                                                && poll_cancel(&cancel_flag, is_cancelled)
                                            {
                                                cancelled = true;
                                                return;
                                            }
                                            if !eligible.contains(raw_rec.player_id) {
                                                continue;
                                            }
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
                                            if has_tombstones && tombstoned.contains(&hand.upload_id)
                                            {
                                                continue;
                                            }
                                            let mut rec = raw_rec;
                                            if apply_overlays {
                                                if !global_filter.matches_hand_non_card(hand, &rec)
                                                {
                                                    continue;
                                                }
                                                overlays.apply(&mut rec);
                                                if global_filter.only_with_hole_cards
                                                    && rec.hole_len == 0
                                                {
                                                    continue;
                                                }
                                            } else if !global_filter.matches_hand(hand, &rec) {
                                                continue;
                                            }
                                            let accs = sink.get_or_insert_mut(rec.player_id);
                                            multi.scratch.reset_for_no_replay(&rec);
                                            batch.eval_replayed_hand_into_fast(
                                                hand,
                                                &rec,
                                                &global_filter,
                                                &multi.scratch,
                                                &mut state,
                                                accs,
                                                false,
                                            );
                                        }
                                    },
                                )?;
                                if cancelled {
                                    return Err(StatsError::Cancelled);
                                }
                            } else if let Some((hp_offsets, _)) = seg.hand_players_index() {
                                let total_slots = hp_offsets.get(n_hands).copied().unwrap_or(0) as usize;
                                if total_slots == 0 || seg.event_block_count() == 0 {
                                    return Ok((
                                        sink,
                                        multi,
                                        state,
                                        blk_buf,
                                        raw_chunk,
                                        hand_order_players,
                                        hand_counts,
                                        overflow_recs,
                                        ev_raw_buf,
                                        ev_buf,
                                    ));
                                }
                                if hand_order_players.len() < total_slots {
                                    hand_order_players.resize(total_slots, ZERO_PLAYER_HAND_REC);
                                }
                                hand_counts.clear();
                                hand_counts.resize(n_hands, 0);
                                overflow_recs.clear();

                                let mut cancelled = false;
                                seg.for_each_player_block_bulk_cancellable(
                                    Some(&cancel_flag),
                                    &mut blk_buf,
                                    &mut raw_chunk,
                                    |blk| {
                                        if cancelled || poll_cancel(&cancel_flag, is_cancelled) {
                                            cancelled = true;
                                            return;
                                        }
                                        for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                            if (idx_b & 63) == 0
                                                && poll_cancel(&cancel_flag, is_cancelled)
                                            {
                                                cancelled = true;
                                                return;
                                            }
                                            if !eligible.contains(raw_rec.player_id) {
                                                continue;
                                            }
                                            if has_tombstones
                                                && tombstoned.contains(&raw_rec.upload_id)
                                            {
                                                continue;
                                            }
                                            if pre_pf != 0
                                                && (raw_rec.preflop_flags & pre_pf) != pre_pf
                                            {
                                                continue;
                                            }
                                            let hi = raw_rec.hand_local_idx as usize;
                                            let Some(hand) = hands.get(hi) else {
                                                continue;
                                            };
                                            if has_tombstones && tombstoned.contains(&hand.upload_id)
                                            {
                                                continue;
                                            }
                                            if hand.board_lens[0] < pre_board {
                                                continue;
                                            }
                                            let mut rec = raw_rec;
                                            if apply_overlays {
                                                if !global_filter.matches_hand_non_card(hand, &rec)
                                                {
                                                    continue;
                                                }
                                                overlays.apply(&mut rec);
                                                if global_filter.only_with_hole_cards
                                                    && rec.hole_len == 0
                                                {
                                                    continue;
                                                }
                                            } else if !global_filter.matches_hand(hand, &rec) {
                                                continue;
                                            }
                                            let cap = (hp_offsets[hi + 1] - hp_offsets[hi]) as usize;
                                            let cnt = hand_counts[hi] as usize;
                                            if cnt < cap && cnt < u8::MAX as usize {
                                                hand_order_players[hp_offsets[hi] as usize + cnt] =
                                                    rec;
                                                hand_counts[hi] = (cnt + 1) as u8;
                                            } else {
                                                overflow_recs.push(rec);
                                            }
                                        }
                                    },
                                )?;
                                if cancelled {
                                    return Err(StatsError::Cancelled);
                                }

                                let is_v2 = seg.is_v2();
                                let n_blocks = seg.event_block_count();
                                let total_blocks = if is_v2 { n_blocks } else { 1 };
                                let mut super_start = 0usize;
                                while super_start < total_blocks {
                                    if poll_cancel(&cancel_flag, is_cancelled) {
                                        return Err(StatsError::Cancelled);
                                    }
                                    let (chunk_end, super_base_off, super_raw_len) = if is_v2 {
                                        let max_end = (super_start + POOL_EVENT_SUPERCHUNK_BLOCKS)
                                            .min(n_blocks);
                                        if let Some((ce, base, raw_len)) = seg
                                            .read_event_superchunk_raw(
                                                super_start,
                                                max_end,
                                                &mut ev_raw_buf,
                                            )?
                                        {
                                            (ce, base, raw_len)
                                        } else {
                                            ((super_start + 1).min(n_blocks), 0, 0)
                                        }
                                    } else {
                                        (1, 0, 0)
                                    };
                                    for blk_idx in super_start..chunk_end {
                                        let (h_start, h_end) = if is_v2 {
                                            let Some(r) = seg.event_block_hand_range(blk_idx) else {
                                                continue;
                                            };
                                            r
                                        } else {
                                            (0, n_hands)
                                        };
                                        let mut blk_loaded = false;
                                        let mut base_ev_off = 0u64;
                                        let mut ev_len = 0usize;
                                        for hi in h_start..h_end {
                                            if (hi & 63) == 0
                                                && poll_cancel(&cancel_flag, is_cancelled)
                                            {
                                                return Err(StatsError::Cancelled);
                                            }
                                            let cnt = hand_counts[hi] as usize;
                                            if cnt == 0 {
                                                continue;
                                            }
                                            let start = hp_offsets[hi] as usize;
                                            let targets = &hand_order_players[start..start + cnt];
                                            let hand = &hands[hi];
                                            let any_needs_replay = targets.iter().any(|rec| {
                                                batch.hand_needs_replay_for_hand(
                                                    hand,
                                                    rec,
                                                    &global_filter,
                                                )
                                            });
                                            let fallback_evs: Vec<EventV2Rec>;
                                            let ev_slice: &[EventV2Rec] =
                                                if !any_needs_replay || hand.event_count == 0 {
                                                    &[]
                                                } else if !is_v2 {
                                                    seg.hand_events(hand)
                                                } else {
                                                    if !blk_loaded {
                                                        let loaded = if super_raw_len > 0 {
                                                            seg.decompress_event_block_from_superchunk(
                                                                blk_idx,
                                                                super_base_off,
                                                                &ev_raw_buf[..super_raw_len],
                                                                &mut ev_buf,
                                                            )?
                                                        } else {
                                                            seg.read_event_block_into(
                                                                blk_idx,
                                                                &mut ev_buf,
                                                            )?
                                                        };
                                                        if let Some((_, _, boff, len)) = loaded {
                                                            base_ev_off = boff;
                                                            ev_len = len;
                                                        }
                                                        blk_loaded = true;
                                                    }
                                                    if let Some(s) = slice_block_events(
                                                        &ev_buf,
                                                        ev_len,
                                                        base_ev_off,
                                                        hand,
                                                    ) {
                                                        s
                                                    } else {
                                                        fallback_evs = seg.read_hand_events(hand)?;
                                                        &fallback_evs
                                                    }
                                                };

                                            if targets.len() >= 2
                                                && multi.replay_hand_multi_seat(
                                                    hand,
                                                    targets,
                                                    ev_slice,
                                                    replay_opts,
                                                )
                                            {
                                                for rec in targets {
                                                    let accs = sink.get_or_insert_mut(rec.player_id);
                                                    multi.eval_seat_into_fast(
                                                        &batch,
                                                        hand,
                                                        rec,
                                                        &global_filter,
                                                        replay_opts.need_after_hero_fold,
                                                        &mut state,
                                                        accs,
                                                        false,
                                                    );
                                                }
                                            } else {
                                                for rec in targets {
                                                    let accs = sink.get_or_insert_mut(rec.player_id);
                                                    if batch.hand_needs_replay_for_hand(
                                                        hand,
                                                        rec,
                                                        &global_filter,
                                                    ) {
                                                        multi.scratch.replay_with_opts(
                                                            hand,
                                                            rec,
                                                            ev_slice,
                                                            replay_opts,
                                                        );
                                                    } else {
                                                        multi.scratch.reset_for_no_replay(rec);
                                                    }
                                                    batch.eval_replayed_hand_into_fast(
                                                        hand,
                                                        rec,
                                                        &global_filter,
                                                        &multi.scratch,
                                                        &mut state,
                                                        accs,
                                                        false,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    super_start = chunk_end;
                                }

                                if !overflow_recs.is_empty() {
                                    overflow_recs
                                        .sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
                                    let mut ov_cursor = EventCursor::new(seg, &mut ev_buf, None);
                                    for rec in overflow_recs.iter() {
                                        let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                            continue;
                                        };
                                        let ev_slice = if batch.hand_needs_replay_for_hand(
                                            hand,
                                            rec,
                                            &global_filter,
                                        ) {
                                            ov_cursor.read(rec.hand_local_idx, || {
                                                poll_cancel(&cancel_flag, is_cancelled)
                                            })?
                                        } else {
                                            &[]
                                        };
                                        let accs = sink.get_or_insert_mut(rec.player_id);
                                        if batch.hand_needs_replay_for_hand(hand, rec, &global_filter) {
                                            multi.scratch.replay_with_opts(
                                                hand,
                                                rec,
                                                ev_slice,
                                                replay_opts,
                                            );
                                        } else {
                                            multi.scratch.reset_for_no_replay(rec);
                                        }
                                        batch.eval_replayed_hand_into_fast(
                                            hand,
                                            rec,
                                            &global_filter,
                                            &multi.scratch,
                                            &mut state,
                                            accs,
                                            false,
                                        );
                                    }
                                }
                            } else {
                                let mut legacy_cancelled = false;
                                let mut idx_l = 0usize;
                                seg.for_each_all_player_hands(|raw_rec| {
                                    if legacy_cancelled {
                                        return;
                                    }
                                    idx_l += 1;
                                    if (idx_l & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                                        legacy_cancelled = true;
                                        return;
                                    }
                                    if !eligible.contains(raw_rec.player_id) {
                                        return;
                                    }
                                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                        return;
                                    }
                                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                        return;
                                    };
                                    let mut rec = raw_rec;
                                    if apply_overlays {
                                        if !global_filter.matches_hand_non_card(hand, &rec) {
                                            return;
                                        }
                                        overlays.apply(&mut rec);
                                        if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                            return;
                                        }
                                    } else if !global_filter.matches_hand(hand, &rec) {
                                        return;
                                    }
                                    let accs = sink.get_or_insert_mut(rec.player_id);
                                    seg.with_hand_events(hand, |events| {
                                        if batch.hand_needs_replay_for_hand(
                                            hand,
                                            &rec,
                                            &global_filter,
                                        ) {
                                            multi.scratch.replay_with_opts(
                                                hand,
                                                &rec,
                                                events,
                                                replay_opts,
                                            );
                                        } else {
                                            multi.scratch.reset_for_no_replay(&rec);
                                        }
                                        batch.eval_replayed_hand_into_fast(
                                            hand,
                                            &rec,
                                            &global_filter,
                                            &multi.scratch,
                                            &mut state,
                                            accs,
                                            false,
                                        );
                                    });
                                });
                                if legacy_cancelled {
                                    return Err(StatsError::Cancelled);
                                }
                            }

                            Ok((
                                sink,
                                multi,
                                state,
                                blk_buf,
                                raw_chunk,
                                hand_order_players,
                                hand_counts,
                                overflow_recs,
                                ev_raw_buf,
                                ev_buf,
                            ))
                        },
                    )
                    .map(|res| res.map(|(sink, _, _, _, _, _, _, _, _, _)| sink))
                    .try_reduce(
                        || PlayerAccSink::new(use_dense, max_pid, n_stats),
                        |mut a, b| {
                            a.merge_from(&b);
                            Ok(a)
                        },
                    )
            })?
            };
            merged.into_entries()
        };

        let req_ids_owned: Vec<String> = stat_ids.iter().map(|s| (*s).to_string()).collect();

        let evaluated: Result<Vec<(u64, HashMap<String, StatResult>)>> = stats_pool().install(|| {
            entries
                .into_par_iter()
                .map(|(pid, accs)| -> Result<(u64, HashMap<String, StatResult>)> {
                    if poll_cancel(&cancel_flag, is_cancelled) {
                        return Err(StatsError::Cancelled);
                    }
                    let mut all_ci: HashMap<String, StatResult> =
                        HashMap::with_capacity(plain_defs.len() + expr_ids.len());
                    for (acc, def) in accs.into_iter().zip(plain_defs.iter()) {
                        let res = acc.into_result(def);
                        all_ci.insert(res.id.to_ascii_lowercase(), res);
                    }
                    let mut expr_cache: HashMap<String, Option<f64>> = HashMap::new();
                    for eid in &expr_ids {
                        let mut visiting = HashSet::new();
                        let val = eval_expression_stat(
                            eid,
                            registry,
                            &all_ci,
                            &mut expr_cache,
                            &mut visiting,
                        )?;
                        all_ci.insert(
                            eid.to_ascii_lowercase(),
                            StatResult::from_expression(eid.clone(), val),
                        );
                    }
                    let mut out = HashMap::with_capacity(req_ids_owned.len());
                    for sid in &req_ids_owned {
                        if let Some(res) = all_ci.get(&sid.to_ascii_lowercase()) {
                            out.insert(sid.clone(), res.clone());
                        }
                    }
                    Ok((pid, out))
                })
                .collect()
        });

        Ok(evaluated?.into_iter().collect())
    }

    /// Ultra-compact per-player computation for plain Frequency/Count stats (`32B CompactFreqAcc` +
    /// thread-count-scaled dense slab + outer-parallel multi-seat superchunk / sidecar scan).
    /// Returns `Ok(None)` if any requested stat is an Expression or `Mean` stat so the caller can
    /// fall back cleanly to [`Self::compute_per_player_cancellable`].
    pub fn compute_per_player_compact_cancellable<F>(
        db: &Database,
        registry: &StatRegistry,
        query: &QueryFilter,
        stat_ids: &[&str],
        min_hands: u64,
        only_player_ids: Option<&HashSet<u64>>,
        is_cancelled: &F,
    ) -> Result<Option<CompactPerPlayerResult>>
    where
        F: Fn() -> bool + Sync,
    {
        if stat_ids.is_empty() {
            return Ok(Some(CompactPerPlayerResult::empty(
                Vec::new(),
                Vec::new(),
                0,
            )));
        }
        if is_cancelled() {
            return Err(StatsError::Cancelled);
        }

        let mut plain_defs: Vec<PlainStatDef> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut stat_slot_for_req: Vec<usize> = Vec::with_capacity(stat_ids.len());
        let mut is_count_slot: Vec<bool> = Vec::new();

        for &sid in stat_ids {
            let def = registry
                .get(sid)
                .ok_or_else(|| StatsError::UnknownStat(sid.to_string()))?;
            match def {
                StatDef::Plain(p) => {
                    if matches!(p.value_mode, StatValueMode::Mean { .. }) {
                        return Ok(None);
                    }
                    let k = p.id.to_ascii_lowercase();
                    let slot = if let Some(&existing) = seen.get(&k) {
                        existing
                    } else {
                        let s = plain_defs.len();
                        seen.insert(k, s);
                        is_count_slot.push(matches!(p.value_mode, StatValueMode::Count));
                        plain_defs.push(p.clone());
                        s
                    };
                    stat_slot_for_req.push(slot);
                }
                StatDef::Expression(_) => return Ok(None),
            }
        }

        let use_summary_min_hands = min_hands > 0
            && !db.is_summary_dirty()
            && db.count_player_summaries().unwrap_or(0) > 0;
        let eligible_set: Option<HashSet<u64>> = if let Some(explicit) = only_player_ids {
            if use_summary_min_hands {
                let by_min: HashSet<u64> = db
                    .list_player_ids_by_min_hands(min_hands)?
                    .into_iter()
                    .collect();
                Some(
                    explicit
                        .iter()
                        .copied()
                        .filter(|id| by_min.contains(id))
                        .collect(),
                )
            } else {
                Some(explicit.clone())
            }
        } else if use_summary_min_hands {
            Some(
                db.list_player_ids_by_min_hands(min_hands)?
                    .into_iter()
                    .collect(),
            )
        } else {
            None
        };

        let n_stats = plain_defs.len();
        if eligible_set.as_ref().is_some_and(HashSet::is_empty) {
            return Ok(Some(CompactPerPlayerResult::empty(
                stat_slot_for_req,
                is_count_slot,
                n_stats,
            )));
        }
        let eligible = EligibleFilter::from_option(eligible_set);

        let batch = CompiledBatch::compile_with_min_street(&plain_defs, 0);
        let global_filter = query.compile(&Subject::AllPlayers);
        let tombstoned = load_tombstoned_set(db)?;
        let has_tombstones = !tombstoned.is_empty();
        let apply_overlays =
            db_has_live_overlays(db) && (query.only_with_hole_cards || batch.needs_hole_cards);
        let needs_dec_stack =
            global_filter.has_decision_stack_filter() || batch.any_per_stat_dec_stack_filter;
        let cancel_flag = AtomicBool::new(false);
        let pre_pf: u64 = if batch.hand_hot.is_empty() && !needs_dec_stack {
            batch.replay_req_pf_flags
        } else {
            0
        };
        let pre_board: u8 = if batch.hand_hot.is_empty() && !needs_dec_stack {
            batch.replay_min_board_len
        } else {
            0
        };

        let overlays = db.card_overlay_view();
        let replay_opts = batch.replay_opts_for_filter(&global_filter);
        let live_segs: Vec<&SegmentReader> = db
            .segments()
            .iter()
            .filter(|seg| {
                let hdr = seg.header();
                if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                    return false;
                }
                global_filter.segment_may_match(hdr)
            })
            .collect();

        let max_pid = db_max_player_id_fast(db);
        let n_threads = stats_pool().current_num_threads();
        let per_thread_budget = dense_slab_budget_per_thread(n_threads);
        let dense_bytes = max_pid
            .saturating_add(1)
            .saturating_mul(n_stats)
            .saturating_mul(std::mem::size_of::<CompactFreqAcc>());
        let use_dense = max_pid > 0 && dense_bytes <= per_thread_budget;

        let sidecar_mode = batch.sidecar_mode::<CompactFreqAcc>(&global_filter, apply_overlays);

        let chunked_sidecar = if sidecar_mode != SidecarExecMode::FullReplay
            && !live_segs.is_empty()
            && live_segs.len() < n_threads * 2
            && crate::decisions_sidecar::has_sidecar_files_for_mode::<CompactFreqAcc>(
                live_segs[0],
                sidecar_mode,
            ) {
            let opened: Vec<Option<crate::decisions_sidecar::SegmentDecisionsSidecar>> = live_segs
                .iter()
                .map(|&seg| {
                    crate::decisions_sidecar::open_sidecar_for_segment::<CompactFreqAcc>(
                        seg,
                        sidecar_mode,
                        global_filter.has_any_stack_filter,
                        has_tombstones,
                    )
                })
                .collect();
            if opened.iter().all(Option::is_some) {
                const PP_SIDECAR_CHUNK_HANDS: usize = 8_192;
                let mut tasks: Vec<(usize, usize, usize)> = Vec::with_capacity(live_segs.len() * 8);
                for (si, &seg) in live_segs.iter().enumerate() {
                    let n_h = seg.hands().len();
                    let mut hs = 0usize;
                    while hs < n_h {
                        let he = (hs + PP_SIDECAR_CHUNK_HANDS).min(n_h);
                        tasks.push((si, hs, he));
                        hs = he;
                    }
                }
                if tasks.is_empty() {
                    Some(CompactAccSink::new(use_dense, max_pid, n_stats))
                } else {
                    let next_task = std::sync::atomic::AtomicUsize::new(0);
                    let n_workers = stats_pool()
                        .current_num_threads()
                        .min(tasks.len())
                        .max(1);
                    Some(stats_pool().install(|| {
                        (0..n_workers)
                            .into_par_iter()
                            .map(|_| -> Result<CompactAccSink> {
                                let mut sink =
                                    CompactAccSink::new(use_dense, max_pid, n_stats);
                                let mut state = EvalState::new(&batch);
                                let mut hand_sc = HandScratch::new();
                                let mut no_rep_sc = HandScratch::new();
                                loop {
                                    let tid = next_task.fetch_add(1, Ordering::Relaxed);
                                    if tid >= tasks.len() {
                                        break;
                                    }
                                    if poll_cancel(&cancel_flag, is_cancelled) {
                                        return Err(StatsError::Cancelled);
                                    }
                                    let (si, hs, he) = tasks[tid];
                                    let seg = live_segs[si];
                                    let sc = opened[si].as_ref().unwrap();
                                    crate::decisions_sidecar::eval_per_player_segment_range_with_sidecar::<
                                        CompactFreqAcc,
                                        _,
                                        _,
                                    >(
                                        seg,
                                        sc,
                                        hs,
                                        he,
                                        &batch,
                                        sidecar_mode,
                                        &global_filter,
                                        &eligible,
                                        has_tombstones,
                                        &tombstoned,
                                        pre_pf,
                                        pre_board,
                                        &cancel_flag,
                                        is_cancelled,
                                        &mut state,
                                        &mut hand_sc,
                                        &mut no_rep_sc,
                                        &mut sink,
                                    )?;
                                }
                                Ok(sink)
                            })
                            .try_reduce(
                                || CompactAccSink::new(use_dense, max_pid, n_stats),
                                |mut a, b| {
                                    a.merge_from(&b);
                                    Ok(a)
                                },
                            )
                    })?)
                }
            } else {
                None
            }
        } else {
            None
        };

        let merged = if let Some(m) = chunked_sidecar {
            m
        } else {
            stats_pool().install(|| {
            live_segs
                .par_iter()
                .try_fold(
                    || {
                        (
                            CompactAccSink::new(use_dense, max_pid, n_stats),
                            MultiSeatScratch::new(),
                            EvalState::new(&batch),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                            Vec::<PlayerHandRec>::new(),
                            Vec::<u8>::new(),
                            Vec::<EventV2Rec>::new(),
                        )
                    },
                    |(
                        mut sink,
                        mut multi,
                        mut state,
                        mut blk_buf,
                        mut raw_chunk,
                        mut hand_order_players,
                        mut hand_counts,
                        mut overflow_recs,
                        mut ev_raw_buf,
                        mut ev_buf,
                    ),
                     &seg|
                     -> Result<_> {
                        if poll_cancel(&cancel_flag, is_cancelled) {
                            return Err(StatsError::Cancelled);
                        }
                        if sidecar_mode != SidecarExecMode::FullReplay
                            && crate::decisions_sidecar::try_eval_per_player_segment_from_sidecar::<
                                CompactFreqAcc,
                                _,
                                _,
                            >(
                                seg,
                                &batch,
                                sidecar_mode,
                                &global_filter,
                                &eligible,
                                has_tombstones,
                                &tombstoned,
                                pre_pf,
                                pre_board,
                                &cancel_flag,
                                is_cancelled,
                                &mut state,
                                &mut sink,
                            )?
                        {
                            return Ok((
                                sink,
                                multi,
                                state,
                                blk_buf,
                                raw_chunk,
                                hand_order_players,
                                hand_counts,
                                overflow_recs,
                                ev_raw_buf,
                                ev_buf,
                            ));
                        }

                        let hands = seg.hands();
                        let n_hands = hands.len();
                        if !batch.needs_replay && !needs_dec_stack {
                            if !apply_overlays && !batch.needs_hole_cards {
                                if let Some(hot) = seg.hand_seats_hot() {
                                    let hot_pids = hot.player_ids();
                                    let hot_pf = hot.preflop_flags();
                                    let hot_packed = hot.packed();
                                    let hot_fin = hot.fin();
                                    let hot_rake = hot.rake_units_col();
                                    let hot_splash = hot.splash_units_col();
                                    let hot_bounty = hot.bounty_units_col();
                                    let hot_u = hot.upload_ids_col();
                                    for (h_idx, hand) in hands.iter().enumerate() {
                                        if (h_idx & 63) == 0
                                            && poll_cancel(&cancel_flag, is_cancelled)
                                        {
                                            return Err(StatsError::Cancelled);
                                        }
                                        if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                            continue;
                                        }
                                        if !global_filter.matches_hand_header(hand) {
                                            continue;
                                        }
                                        let range = hot.hand_seat_range(h_idx);
                                        for s in range {
                                            let pid = hot_pids[s];
                                            if !eligible.contains(pid) {
                                                continue;
                                            }
                                            let uid_up = hot_u.map_or(hand.upload_id, |u| u[s]);
                                            if has_tombstones && tombstoned.contains(&uid_up) {
                                                continue;
                                            }
                                            let p = hot_packed[s];
                                            let f = hot_fin[s];
                                            let rec = PlayerHandRec {
                                                player_id: pid,
                                                hand_uid: hand.hand_uid,
                                                hand_local_idx: h_idx as u32,
                                                upload_id: uid_up,
                                                starting_stack: f.starting_stack,
                                                bounty_units: hot_bounty.map_or(0, |b| b[s]),
                                                net_units: f.net_units,
                                                ev_net_units: f.ev_net_units,
                                                rake_units: hot_rake.map_or(0, |r| r[s]),
                                                splash_units: hot_splash.map_or(0, |sp| sp[s]),
                                                preflop_flags: hot_pf[s],
                                                seat_idx: p.seat_idx(),
                                                seat_no: 0,
                                                position: p.position(),
                                                hole_len: p.hole_len(),
                                                hole_cards: [0; 6],
                                                flop_hand_class: 0,
                                                turn_hand_class: 0,
                                                river_hand_class: 0,
                                                _pad: [0; 3],
                                            };
                                            if !global_filter.matches_hand(hand, &rec) {
                                                continue;
                                            }
                                            let accs = sink.get_or_insert_mut(pid);
                                            multi.scratch.reset_for_no_replay(&rec);
                                            batch.eval_replayed_hand_into_fast(
                                                hand,
                                                &rec,
                                                &global_filter,
                                                &multi.scratch,
                                                &mut state,
                                                accs,
                                                false,
                                            );
                                        }
                                    }
                                    return Ok((
                                        sink,
                                        multi,
                                        state,
                                        blk_buf,
                                        raw_chunk,
                                        hand_order_players,
                                        hand_counts,
                                        overflow_recs,
                                        ev_raw_buf,
                                        ev_buf,
                                    ));
                                }
                            }
                            let mut cancelled = false;
                            seg.for_each_player_block_bulk_cancellable(
                                Some(&cancel_flag),
                                &mut blk_buf,
                                &mut raw_chunk,
                                |blk| {
                                    if cancelled || poll_cancel(&cancel_flag, is_cancelled) {
                                        cancelled = true;
                                        return;
                                    }
                                    for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                        if (idx_b & 63) == 0
                                            && poll_cancel(&cancel_flag, is_cancelled)
                                        {
                                            cancelled = true;
                                            return;
                                        }
                                        if !eligible.contains(raw_rec.player_id) {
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
                                        let mut rec = raw_rec;
                                        if apply_overlays {
                                            if !global_filter.matches_hand_non_card(hand, &rec) {
                                                continue;
                                            }
                                            overlays.apply(&mut rec);
                                            if global_filter.only_with_hole_cards && rec.hole_len == 0
                                            {
                                                continue;
                                            }
                                        } else if !global_filter.matches_hand(hand, &rec) {
                                            continue;
                                        }
                                        let accs = sink.get_or_insert_mut(rec.player_id);
                                        multi.scratch.reset_for_no_replay(&rec);
                                        batch.eval_replayed_hand_into_fast(
                                            hand,
                                            &rec,
                                            &global_filter,
                                            &multi.scratch,
                                            &mut state,
                                            accs,
                                            false,
                                        );
                                    }
                                },
                            )?;
                            if cancelled {
                                return Err(StatsError::Cancelled);
                            }
                        } else if let Some((hp_offsets, _)) = seg.hand_players_index() {
                            let total_slots = hp_offsets.get(n_hands).copied().unwrap_or(0) as usize;
                            if total_slots == 0 || seg.event_block_count() == 0 {
                                return Ok((
                                    sink,
                                    multi,
                                    state,
                                    blk_buf,
                                    raw_chunk,
                                    hand_order_players,
                                    hand_counts,
                                    overflow_recs,
                                    ev_raw_buf,
                                    ev_buf,
                                ));
                            }
                            if hand_order_players.len() < total_slots {
                                hand_order_players.resize(total_slots, ZERO_PLAYER_HAND_REC);
                            }
                            hand_counts.clear();
                            hand_counts.resize(n_hands, 0);
                            overflow_recs.clear();

                            let mut cancelled = false;
                            seg.for_each_player_block_bulk_cancellable(
                                Some(&cancel_flag),
                                &mut blk_buf,
                                &mut raw_chunk,
                                |blk| {
                                    if cancelled || poll_cancel(&cancel_flag, is_cancelled) {
                                        cancelled = true;
                                        return;
                                    }
                                    for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                        if (idx_b & 63) == 0
                                            && poll_cancel(&cancel_flag, is_cancelled)
                                        {
                                            cancelled = true;
                                            return;
                                        }
                                        if !eligible.contains(raw_rec.player_id) {
                                            continue;
                                        }
                                        if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                            continue;
                                        }
                                        if pre_pf != 0 && (raw_rec.preflop_flags & pre_pf) != pre_pf
                                        {
                                            continue;
                                        }
                                        let hi = raw_rec.hand_local_idx as usize;
                                        let Some(hand) = hands.get(hi) else {
                                            continue;
                                        };
                                        if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                            continue;
                                        }
                                        if hand.board_lens[0] < pre_board {
                                            continue;
                                        }
                                        let mut rec = raw_rec;
                                        if apply_overlays {
                                            if !global_filter.matches_hand_non_card(hand, &rec) {
                                                continue;
                                            }
                                            overlays.apply(&mut rec);
                                            if global_filter.only_with_hole_cards && rec.hole_len == 0
                                            {
                                                continue;
                                            }
                                        } else if !global_filter.matches_hand(hand, &rec) {
                                            continue;
                                        }
                                        let cap = (hp_offsets[hi + 1] - hp_offsets[hi]) as usize;
                                        let cnt = hand_counts[hi] as usize;
                                        if cnt < cap && cnt < u8::MAX as usize {
                                            hand_order_players[hp_offsets[hi] as usize + cnt] = rec;
                                            hand_counts[hi] = (cnt + 1) as u8;
                                        } else {
                                            overflow_recs.push(rec);
                                        }
                                    }
                                },
                            )?;
                            if cancelled {
                                return Err(StatsError::Cancelled);
                            }

                            let is_v2 = seg.is_v2();
                            let n_blocks = seg.event_block_count();
                            let total_blocks = if is_v2 { n_blocks } else { 1 };
                            let mut super_start = 0usize;
                            while super_start < total_blocks {
                                if poll_cancel(&cancel_flag, is_cancelled) {
                                    return Err(StatsError::Cancelled);
                                }
                                let (chunk_end, super_base_off, super_raw_len) = if is_v2 {
                                    let max_end =
                                        (super_start + POOL_EVENT_SUPERCHUNK_BLOCKS).min(n_blocks);
                                    if let Some((ce, base, raw_len)) = seg.read_event_superchunk_raw(
                                        super_start,
                                        max_end,
                                        &mut ev_raw_buf,
                                    )? {
                                        (ce, base, raw_len)
                                    } else {
                                        ((super_start + 1).min(n_blocks), 0, 0)
                                    }
                                } else {
                                    (1, 0, 0)
                                };
                                for blk_idx in super_start..chunk_end {
                                    let (h_start, h_end) = if is_v2 {
                                        let Some(r) = seg.event_block_hand_range(blk_idx) else {
                                            continue;
                                        };
                                        r
                                    } else {
                                        (0, n_hands)
                                    };
                                    let mut blk_loaded = false;
                                    let mut base_ev_off = 0u64;
                                    let mut ev_len = 0usize;
                                    for hi in h_start..h_end {
                                        if (hi & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled)
                                        {
                                            return Err(StatsError::Cancelled);
                                        }
                                        let cnt = hand_counts[hi] as usize;
                                        if cnt == 0 {
                                            continue;
                                        }
                                        let start = hp_offsets[hi] as usize;
                                        let targets = &hand_order_players[start..start + cnt];
                                        let hand = &hands[hi];
                                        let any_needs_replay = targets.iter().any(|rec| {
                                            batch.hand_needs_replay_for_sink::<CompactFreqAcc>(
                                                hand,
                                                rec,
                                                &global_filter,
                                            )
                                        });
                                        let fallback_evs: Vec<EventV2Rec>;
                                        let ev_slice: &[EventV2Rec] =
                                            if !any_needs_replay || hand.event_count == 0 {
                                                &[]
                                            } else if !is_v2 {
                                                seg.hand_events(hand)
                                            } else {
                                                if !blk_loaded {
                                                    let loaded = if super_raw_len > 0 {
                                                        seg.decompress_event_block_from_superchunk(
                                                            blk_idx,
                                                            super_base_off,
                                                            &ev_raw_buf[..super_raw_len],
                                                            &mut ev_buf,
                                                        )?
                                                    } else {
                                                        seg.read_event_block_into(
                                                            blk_idx,
                                                            &mut ev_buf,
                                                        )?
                                                    };
                                                    if let Some((_, _, boff, len)) = loaded {
                                                        base_ev_off = boff;
                                                        ev_len = len;
                                                    }
                                                    blk_loaded = true;
                                                }
                                                if let Some(s) = slice_block_events(
                                                    &ev_buf,
                                                    ev_len,
                                                    base_ev_off,
                                                    hand,
                                                ) {
                                                    s
                                                } else {
                                                    fallback_evs = seg.read_hand_events(hand)?;
                                                    &fallback_evs
                                                }
                                            };

                                        if batch.simple_hand_flags_only
                                            && !global_filter.has_any_stack_filter
                                            && !ev_slice.is_empty()
                                            && multi.replay_hand_flags_only(
                                                hand,
                                                targets,
                                                ev_slice,
                                                replay_opts.max_street,
                                            )
                                        {
                                            for rec in targets {
                                                let accs = sink.get_or_insert_mut(rec.player_id);
                                                multi.eval_seat_into_fast(
                                                    &batch,
                                                    hand,
                                                    rec,
                                                    &global_filter,
                                                    false,
                                                    &mut state,
                                                    accs,
                                                    false,
                                                );
                                            }
                                        } else if targets.len() >= 2
                                            && multi.replay_hand_multi_seat(
                                                hand,
                                                targets,
                                                ev_slice,
                                                replay_opts,
                                            )
                                        {
                                            for rec in targets {
                                                let accs = sink.get_or_insert_mut(rec.player_id);
                                                multi.eval_seat_into_fast(
                                                    &batch,
                                                    hand,
                                                    rec,
                                                    &global_filter,
                                                    replay_opts.need_after_hero_fold,
                                                    &mut state,
                                                    accs,
                                                    false,
                                                );
                                            }
                                        } else {
                                            for rec in targets {
                                                let accs = sink.get_or_insert_mut(rec.player_id);
                                                if batch.only_acted_pre_vpip_pfr
                                                    && !global_filter.has_any_stack_filter
                                                {
                                                    if let Some((ap, vp, pf, sf)) =
                                                        exact_preflop_flags_without_replay(
                                                            hand,
                                                            rec,
                                                            batch.acted_pre_needs_saw_flop,
                                                            batch.acted_pre_needs_pfr,
                                                        )
                                                    {
                                                        multi.scratch.reset_for_no_replay(rec);
                                                        multi.scratch.acted_pre = ap;
                                                        multi.scratch.vpip = vp;
                                                        multi.scratch.pfr = pf;
                                                        multi.scratch.saw_flop = sf;
                                                        batch.eval_replayed_hand_into_fast(
                                                            hand,
                                                            rec,
                                                            &global_filter,
                                                            &multi.scratch,
                                                            &mut state,
                                                            accs,
                                                            false,
                                                        );
                                                        continue;
                                                    }
                                                }
                                                if batch.hand_needs_replay_for_hand(
                                                    hand,
                                                    rec,
                                                    &global_filter,
                                                ) {
                                                    multi.scratch.replay_with_opts(
                                                        hand,
                                                        rec,
                                                        ev_slice,
                                                        replay_opts,
                                                    );
                                                } else {
                                                    multi.scratch.reset_for_no_replay(rec);
                                                }
                                                batch.eval_replayed_hand_into_fast(
                                                    hand,
                                                    rec,
                                                    &global_filter,
                                                    &multi.scratch,
                                                    &mut state,
                                                    accs,
                                                    false,
                                                );
                                            }
                                        }
                                    }
                                }
                                super_start = chunk_end;
                            }

                            if !overflow_recs.is_empty() {
                                overflow_recs
                                    .sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
                                let mut ov_cursor = EventCursor::new(seg, &mut ev_buf, None);
                                for rec in overflow_recs.iter() {
                                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                        continue;
                                    };
                                    let ev_slice = if batch.hand_needs_replay_for_hand(
                                        hand,
                                        rec,
                                        &global_filter,
                                    ) {
                                        ov_cursor.read(rec.hand_local_idx, || {
                                            poll_cancel(&cancel_flag, is_cancelled)
                                        })?
                                    } else {
                                        &[]
                                    };
                                    let accs = sink.get_or_insert_mut(rec.player_id);
                                    if batch.hand_needs_replay_for_hand(hand, rec, &global_filter) {
                                        multi.scratch.replay_with_opts(
                                            hand,
                                            rec,
                                            ev_slice,
                                            replay_opts,
                                        );
                                    } else {
                                        multi.scratch.reset_for_no_replay(rec);
                                    }
                                    batch.eval_replayed_hand_into_fast(
                                        hand,
                                        rec,
                                        &global_filter,
                                        &multi.scratch,
                                        &mut state,
                                        accs,
                                        false,
                                    );
                                }
                            }
                        } else {
                            let mut legacy_cancelled = false;
                            let mut idx_l = 0usize;
                            seg.for_each_all_player_hands(|raw_rec| {
                                if legacy_cancelled {
                                    return;
                                }
                                idx_l += 1;
                                if (idx_l & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                                    legacy_cancelled = true;
                                    return;
                                }
                                if !eligible.contains(raw_rec.player_id) {
                                    return;
                                }
                                if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                    return;
                                }
                                let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                    return;
                                };
                                let mut rec = raw_rec;
                                if apply_overlays {
                                    if !global_filter.matches_hand_non_card(hand, &rec) {
                                        return;
                                    }
                                    overlays.apply(&mut rec);
                                    if global_filter.only_with_hole_cards && rec.hole_len == 0 {
                                        return;
                                    }
                                } else if !global_filter.matches_hand(hand, &rec) {
                                    return;
                                }
                                let accs = sink.get_or_insert_mut(rec.player_id);
                                seg.with_hand_events(hand, |events| {
                                    if batch.hand_needs_replay_for_hand(hand, &rec, &global_filter) {
                                        multi.scratch.replay_with_opts(
                                            hand,
                                            &rec,
                                            events,
                                            replay_opts,
                                        );
                                    } else {
                                        multi.scratch.reset_for_no_replay(&rec);
                                    }
                                    batch.eval_replayed_hand_into_fast(
                                        hand,
                                        &rec,
                                        &global_filter,
                                        &multi.scratch,
                                        &mut state,
                                        accs,
                                        false,
                                    );
                                });
                            });
                            if legacy_cancelled {
                                return Err(StatsError::Cancelled);
                            }
                        }

                        Ok((
                            sink,
                            multi,
                            state,
                            blk_buf,
                            raw_chunk,
                            hand_order_players,
                            hand_counts,
                            overflow_recs,
                            ev_raw_buf,
                            ev_buf,
                        ))
                    },
                )
                .map(|res| res.map(|(sink, _, _, _, _, _, _, _, _, _)| sink))
                .try_reduce(
                    || CompactAccSink::new(use_dense, max_pid, n_stats),
                    |mut a, b| {
                        a.merge_from(&b);
                        Ok(a)
                    },
                )
        })?
        };

        Ok(Some(merged.into_result(stat_slot_for_req, is_count_slot)))
    }

    /// Single-pass multi-subject evaluation (Hero vs Alias vs Cohort vs Pool in ONE scan + ONE
    /// `MultiSeatScratch` replay / sidecar pass!). Matches running [`Self::compute_cancellable`]
    /// separately per query with 100% bit-exact parity.
    pub fn compute_multi_subject_cancellable<F>(
        db: &Database,
        registry: &StatRegistry,
        queries: &[MultiSubjectQuery<'_>],
        stat_ids: &[&str],
        is_cancelled: &F,
    ) -> Result<Vec<HashMap<String, StatResult>>>
    where
        F: Fn() -> bool + Sync,
    {
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        if queries.len() == 1 {
            return Ok(vec![Self::compute_cancellable(
                db,
                registry,
                queries[0].subject,
                queries[0].filter,
                stat_ids,
                is_cancelled,
            )?]);
        }
        if stat_ids.is_empty() {
            return Ok(vec![HashMap::new(); queries.len()]);
        }
        if is_cancelled() {
            return Err(StatsError::Cancelled);
        }

        let mut plain_ids_ordered: Vec<String> = Vec::new();
        let mut plain_seen: HashSet<String> = HashSet::new();
        let mut expr_ids: Vec<String> = Vec::new();

        for &sid in stat_ids {
            let def = registry
                .get(sid)
                .ok_or_else(|| StatsError::UnknownStat(sid.to_string()))?;
            match def {
                StatDef::Plain(p) => {
                    let k = p.id.to_ascii_lowercase();
                    if plain_seen.insert(k) {
                        plain_ids_ordered.push(p.id.clone());
                    }
                }
                StatDef::Expression(e) => {
                    expr_ids.push(e.id.clone());
                    for dep in registry.resolve_plain_dependencies(&e.id)? {
                        let k = dep.to_ascii_lowercase();
                        if plain_seen.insert(k) {
                            plain_ids_ordered.push(dep);
                        }
                    }
                }
            }
        }

        let plain_defs: Vec<PlainStatDef> = plain_ids_ordered
            .iter()
            .filter_map(|id| registry.get_plain(id).cloned())
            .collect();

        let mut min_max_street = 0u8;
        let mut visited_exprs = HashSet::new();
        for eid in &expr_ids {
            min_max_street =
                min_max_street.max(collect_expr_min_street(eid, registry, &mut visited_exprs));
        }

        let n_queries = queries.len();
        let n_stats = plain_defs.len();
        let batch = CompiledBatch::compile_with_min_street(&plain_defs, min_max_street);
        let router = SubjectRouter::build(queries);
        let tombstoned = load_tombstoned_set(db)?;
        let has_tombstones = !tombstoned.is_empty();
        let apply_overlays =
            db_has_live_overlays(db) && (router.any_only_with_hole_cards || batch.needs_hole_cards);
        let overlays = db.card_overlay_view();
        let cancel_flag = AtomicBool::new(false);

        let mut replay_opts = batch.replay_opts;
        if router.any_decision_stack_filter {
            replay_opts.max_street = 3;
            replay_opts.need_after_hero_fold |= router.any_needs_starting_eff_stack;
        }

        // Compute conservative shared sidecar mode across all queries
        let mut sidecar_mode = SidecarExecMode::HandTagsOnly;
        for cf in &router.compiled_filters {
            let m = batch.sidecar_mode::<StatAccumulator>(cf, apply_overlays);
            sidecar_mode = sidecar_mode.merge(m);
        }

        let live_segs: Vec<&SegmentReader> = db
            .segments()
            .iter()
            .filter(|seg| {
                let hdr = seg.header();
                if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                    return false;
                }
                router.segment_may_match_any(hdr)
            })
            .collect();

        let totals_by_query: Vec<Vec<StatAccumulator>> = if n_stats == 0 || live_segs.is_empty() {
            vec![vec![StatAccumulator::default(); n_stats]; n_queries]
        } else {
            stats_pool().install(|| {
                live_segs
                    .par_iter()
                    .try_fold(
                        || {
                            (
                                vec![vec![StatAccumulator::default(); n_stats]; n_queries],
                                MultiSeatScratch::new(),
                                EvalState::new(&batch),
                                Vec::<u32>::with_capacity(n_queries),
                                Vec::<PlayerHandRec>::new(),
                                Vec::<u8>::new(),
                                Vec::<PlayerHandRec>::new(),
                                Vec::<u8>::new(),
                                Vec::<PlayerHandRec>::new(),
                                Vec::<u8>::new(),
                                Vec::<EventV2Rec>::new(),
                            )
                        },
                        |(
                            mut accs_q,
                            mut multi,
                            mut state,
                            mut matched_q,
                            mut blk_buf,
                            mut raw_chunk,
                            mut hand_order_players,
                            mut hand_counts,
                            mut overflow_recs,
                            mut ev_raw_buf,
                            mut ev_buf,
                        ),
                         &seg|
                         -> Result<_> {
                            if poll_cancel(&cancel_flag, is_cancelled) {
                                return Err(StatsError::Cancelled);
                            }
                            if sidecar_mode != SidecarExecMode::FullReplay
                                && crate::decisions_sidecar::try_eval_multi_subject_segment_from_sidecar(
                                    seg,
                                    &batch,
                                    sidecar_mode,
                                    &router,
                                    has_tombstones,
                                    &tombstoned,
                                    &cancel_flag,
                                    is_cancelled,
                                    &mut state,
                                    &mut matched_q,
                                    &mut accs_q,
                                )?
                            {
                                return Ok((
                                    accs_q,
                                    multi,
                                    state,
                                    matched_q,
                                    blk_buf,
                                    raw_chunk,
                                    hand_order_players,
                                    hand_counts,
                                    overflow_recs,
                                    ev_raw_buf,
                                    ev_buf,
                                ));
                            }

                            let hands = seg.hands();
                            let n_hands = hands.len();
                            let Some((hp_offsets, _)) = seg.hand_players_index() else {
                                let mut legacy_cancelled = false;
                                let mut idx_l = 0usize;
                                seg.for_each_all_player_hands(|raw_rec| {
                                    if legacy_cancelled {
                                        return;
                                    }
                                    idx_l += 1;
                                    if (idx_l & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled) {
                                        legacy_cancelled = true;
                                        return;
                                    }
                                    if !router.player_may_match_any(raw_rec.player_id) {
                                        return;
                                    }
                                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                        return;
                                    }
                                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                                        return;
                                    };
                                    let mut rec = raw_rec;
                                    if apply_overlays {
                                        overlays.apply(&mut rec);
                                    }
                                    router.match_queries(hand, &rec, false, &mut matched_q);
                                    if matched_q.is_empty() {
                                        return;
                                    }
                                    seg.with_hand_events(hand, |events| {
                                        let any_nr = matched_q.iter().any(|&qi| {
                                            batch.hand_needs_replay_for_hand(
                                                hand,
                                                &rec,
                                                &router.compiled_filters[qi as usize],
                                            )
                                        });
                                        if any_nr {
                                            multi.scratch.replay_with_opts(
                                                hand,
                                                &rec,
                                                events,
                                                replay_opts,
                                            );
                                        } else {
                                            multi.scratch.reset_for_no_replay(&rec);
                                        }
                                        for &qi in &matched_q {
                                            batch.eval_replayed_hand_into_fast(
                                                hand,
                                                &rec,
                                                &router.compiled_filters[qi as usize],
                                                &multi.scratch,
                                                &mut state,
                                                &mut accs_q[qi as usize],
                                                false,
                                            );
                                        }
                                    });
                                });
                                if legacy_cancelled {
                                    return Err(StatsError::Cancelled);
                                }
                                return Ok((
                                    accs_q,
                                    multi,
                                    state,
                                    matched_q,
                                    blk_buf,
                                    raw_chunk,
                                    hand_order_players,
                                    hand_counts,
                                    overflow_recs,
                                    ev_raw_buf,
                                    ev_buf,
                                ));
                            };

                            let total_slots = hp_offsets.get(n_hands).copied().unwrap_or(0) as usize;
                            if total_slots == 0 || seg.event_block_count() == 0 {
                                return Ok((
                                    accs_q,
                                    multi,
                                    state,
                                    matched_q,
                                    blk_buf,
                                    raw_chunk,
                                    hand_order_players,
                                    hand_counts,
                                    overflow_recs,
                                    ev_raw_buf,
                                    ev_buf,
                                ));
                            }
                            if hand_order_players.len() < total_slots {
                                hand_order_players.resize(total_slots, ZERO_PLAYER_HAND_REC);
                            }
                            hand_counts.clear();
                            hand_counts.resize(n_hands, 0);
                            overflow_recs.clear();

                            let mut cancelled = false;
                            seg.for_each_player_block_bulk_cancellable(
                                Some(&cancel_flag),
                                &mut blk_buf,
                                &mut raw_chunk,
                                |blk| {
                                    if cancelled || poll_cancel(&cancel_flag, is_cancelled) {
                                        cancelled = true;
                                        return;
                                    }
                                    for (idx_b, &raw_rec) in blk.iter().enumerate() {
                                        if (idx_b & 63) == 0
                                            && poll_cancel(&cancel_flag, is_cancelled)
                                        {
                                            cancelled = true;
                                            return;
                                        }
                                        if !router.player_may_match_any(raw_rec.player_id) {
                                            continue;
                                        }
                                        if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                                            continue;
                                        }
                                        let hi = raw_rec.hand_local_idx as usize;
                                        let Some(hand) = hands.get(hi) else {
                                            continue;
                                        };
                                        if has_tombstones && tombstoned.contains(&hand.upload_id) {
                                            continue;
                                        }
                                        let mut rec = raw_rec;
                                        if apply_overlays {
                                            router.match_queries(hand, &rec, true, &mut matched_q);
                                            if matched_q.is_empty() {
                                                continue;
                                            }
                                            overlays.apply(&mut rec);
                                        }
                                        router.match_queries(hand, &rec, false, &mut matched_q);
                                        if matched_q.is_empty() {
                                            continue;
                                        }
                                        let cap = (hp_offsets[hi + 1] - hp_offsets[hi]) as usize;
                                        let cnt = hand_counts[hi] as usize;
                                        if cnt < cap && cnt < u8::MAX as usize {
                                            hand_order_players[hp_offsets[hi] as usize + cnt] = rec;
                                            hand_counts[hi] = (cnt + 1) as u8;
                                        } else {
                                            overflow_recs.push(rec);
                                        }
                                    }
                                },
                            )?;
                            if cancelled {
                                return Err(StatsError::Cancelled);
                            }

                            let is_v2 = seg.is_v2();
                            let n_blocks = seg.event_block_count();
                            let total_blocks = if is_v2 { n_blocks } else { 1 };
                            let mut super_start = 0usize;
                            while super_start < total_blocks {
                                if poll_cancel(&cancel_flag, is_cancelled) {
                                    return Err(StatsError::Cancelled);
                                }
                                let (chunk_end, super_base_off, super_raw_len) = if is_v2 {
                                    let max_end =
                                        (super_start + POOL_EVENT_SUPERCHUNK_BLOCKS).min(n_blocks);
                                    if let Some((ce, base, raw_len)) = seg.read_event_superchunk_raw(
                                        super_start,
                                        max_end,
                                        &mut ev_raw_buf,
                                    )? {
                                        (ce, base, raw_len)
                                    } else {
                                        ((super_start + 1).min(n_blocks), 0, 0)
                                    }
                                } else {
                                    (1, 0, 0)
                                };
                                for blk_idx in super_start..chunk_end {
                                    let (h_start, h_end) = if is_v2 {
                                        let Some(r) = seg.event_block_hand_range(blk_idx) else {
                                            continue;
                                        };
                                        r
                                    } else {
                                        (0, n_hands)
                                    };
                                    let mut blk_loaded = false;
                                    let mut base_ev_off = 0u64;
                                    let mut ev_len = 0usize;
                                    for hi in h_start..h_end {
                                        if (hi & 63) == 0 && poll_cancel(&cancel_flag, is_cancelled)
                                        {
                                            return Err(StatsError::Cancelled);
                                        }
                                        let cnt = hand_counts[hi] as usize;
                                        if cnt == 0 {
                                            continue;
                                        }
                                        let start = hp_offsets[hi] as usize;
                                        let targets = &hand_order_players[start..start + cnt];
                                        let hand = &hands[hi];
                                        let any_needs_replay = batch.needs_replay
                                            || router.any_decision_stack_filter;
                                        let fallback_evs: Vec<EventV2Rec>;
                                        let ev_slice: &[EventV2Rec] =
                                            if !any_needs_replay || hand.event_count == 0 {
                                                &[]
                                            } else if !is_v2 {
                                                seg.hand_events(hand)
                                            } else {
                                                if !blk_loaded {
                                                    let loaded = if super_raw_len > 0 {
                                                        seg.decompress_event_block_from_superchunk(
                                                            blk_idx,
                                                            super_base_off,
                                                            &ev_raw_buf[..super_raw_len],
                                                            &mut ev_buf,
                                                        )?
                                                    } else {
                                                        seg.read_event_block_into(
                                                            blk_idx,
                                                            &mut ev_buf,
                                                        )?
                                                    };
                                                    if let Some((_, _, boff, len)) = loaded {
                                                        base_ev_off = boff;
                                                        ev_len = len;
                                                    }
                                                    blk_loaded = true;
                                                }
                                                if let Some(s) = slice_block_events(
                                                    &ev_buf,
                                                    ev_len,
                                                    base_ev_off,
                                                    hand,
                                                ) {
                                                    s
                                                } else {
                                                    fallback_evs = seg.read_hand_events(hand)?;
                                                    &fallback_evs
                                                }
                                            };

                                        if targets.len() >= 2
                                            && multi.replay_hand_multi_seat(
                                                hand,
                                                targets,
                                                ev_slice,
                                                replay_opts,
                                            )
                                        {
                                            let mut aux_scratch: Option<HandScratch> = None;
                                            for rec in targets {
                                                router.match_queries(
                                                    hand,
                                                    rec,
                                                    false,
                                                    &mut matched_q,
                                                );
                                                for &qi in &matched_q {
                                                    let cf = &router.compiled_filters[qi as usize];
                                                    let q_opts = batch.replay_opts_for_filter(cf);
                                                    let q_nr = batch.hand_needs_replay_for_hand(
                                                        hand, rec, cf,
                                                    );
                                                    if !q_nr {
                                                        let sc = aux_scratch
                                                            .get_or_insert_with(HandScratch::new);
                                                        sc.reset_for_no_replay(rec);
                                                        batch.eval_replayed_hand_into_fast(
                                                            hand,
                                                            rec,
                                                            cf,
                                                            sc,
                                                            &mut state,
                                                            &mut accs_q[qi as usize],
                                                            false,
                                                        );
                                                    } else if replay_opts.max_street
                                                        != q_opts.max_street
                                                        || replay_opts.need_after_hero_fold
                                                            != q_opts.need_after_hero_fold
                                                    {
                                                        let sc = aux_scratch
                                                            .get_or_insert_with(HandScratch::new);
                                                        sc.replay_with_opts(
                                                            hand, rec, ev_slice, q_opts,
                                                        );
                                                        batch.eval_replayed_hand_into_fast(
                                                            hand,
                                                            rec,
                                                            cf,
                                                            sc,
                                                            &mut state,
                                                            &mut accs_q[qi as usize],
                                                            false,
                                                        );
                                                    } else {
                                                        multi.eval_seat_into_fast(
                                                            &batch,
                                                            hand,
                                                            rec,
                                                            cf,
                                                            q_opts.need_after_hero_fold,
                                                            &mut state,
                                                            &mut accs_q[qi as usize],
                                                            false,
                                                        );
                                                    }
                                                }
                                            }
                                        } else {
                                            let mut aux_scratch: Option<HandScratch> = None;
                                            for rec in targets {
                                                router.match_queries(
                                                    hand,
                                                    rec,
                                                    false,
                                                    &mut matched_q,
                                                );
                                                if matched_q.is_empty() {
                                                    continue;
                                                }
                                                let any_nr = matched_q.iter().any(|&qi| {
                                                    batch.hand_needs_replay_for_hand(
                                                        hand,
                                                        rec,
                                                        &router.compiled_filters[qi as usize],
                                                    )
                                                });
                                                if any_nr {
                                                    multi.scratch.replay_with_opts(
                                                        hand,
                                                        rec,
                                                        ev_slice,
                                                        replay_opts,
                                                    );
                                                } else {
                                                    multi.scratch.reset_for_no_replay(rec);
                                                }
                                                for &qi in &matched_q {
                                                    let cf = &router.compiled_filters[qi as usize];
                                                    let q_opts = batch.replay_opts_for_filter(cf);
                                                    let q_nr = batch.hand_needs_replay_for_hand(
                                                        hand, rec, cf,
                                                    );
                                                    if !q_nr && any_nr {
                                                        let sc = aux_scratch
                                                            .get_or_insert_with(HandScratch::new);
                                                        sc.reset_for_no_replay(rec);
                                                        batch.eval_replayed_hand_into_fast(
                                                            hand,
                                                            rec,
                                                            cf,
                                                            sc,
                                                            &mut state,
                                                            &mut accs_q[qi as usize],
                                                            false,
                                                        );
                                                    } else if q_nr
                                                        && (replay_opts.max_street
                                                            != q_opts.max_street
                                                            || replay_opts.need_after_hero_fold
                                                                != q_opts.need_after_hero_fold)
                                                    {
                                                        let sc = aux_scratch
                                                            .get_or_insert_with(HandScratch::new);
                                                        sc.replay_with_opts(
                                                            hand, rec, ev_slice, q_opts,
                                                        );
                                                        batch.eval_replayed_hand_into_fast(
                                                            hand,
                                                            rec,
                                                            cf,
                                                            sc,
                                                            &mut state,
                                                            &mut accs_q[qi as usize],
                                                            false,
                                                        );
                                                    } else {
                                                        batch.eval_replayed_hand_into_fast(
                                                            hand,
                                                            rec,
                                                            cf,
                                                            &multi.scratch,
                                                            &mut state,
                                                            &mut accs_q[qi as usize],
                                                            false,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                super_start = chunk_end;
                            }

                            if !overflow_recs.is_empty() {
                                overflow_recs
                                    .sort_unstable_by_key(|r| (r.hand_local_idx, r.seat_idx));
                                let mut ov_cursor = EventCursor::new(seg, &mut ev_buf, None);
                                for rec in overflow_recs.iter() {
                                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                        continue;
                                    };
                                    router.match_queries(hand, rec, false, &mut matched_q);
                                    if matched_q.is_empty() {
                                        continue;
                                    }
                                    let any_nr = matched_q.iter().any(|&qi| {
                                        batch.hand_needs_replay_for_hand(
                                            hand,
                                            rec,
                                            &router.compiled_filters[qi as usize],
                                        )
                                    });
                                    let ev_slice = if any_nr {
                                        ov_cursor.read(rec.hand_local_idx, || {
                                            poll_cancel(&cancel_flag, is_cancelled)
                                        })?
                                    } else {
                                        &[]
                                    };
                                    if any_nr {
                                        multi.scratch.replay_with_opts(
                                            hand,
                                            rec,
                                            ev_slice,
                                            replay_opts,
                                        );
                                    } else {
                                        multi.scratch.reset_for_no_replay(rec);
                                    }
                                    let mut aux_scratch: Option<HandScratch> = None;
                                    for &qi in &matched_q {
                                        let cf = &router.compiled_filters[qi as usize];
                                        let q_opts = batch.replay_opts_for_filter(cf);
                                        let q_nr = batch.hand_needs_replay_for_hand(hand, rec, cf);
                                        if !q_nr && any_nr {
                                            let sc = aux_scratch.get_or_insert_with(HandScratch::new);
                                            sc.reset_for_no_replay(rec);
                                            batch.eval_replayed_hand_into_fast(
                                                hand,
                                                rec,
                                                cf,
                                                sc,
                                                &mut state,
                                                &mut accs_q[qi as usize],
                                                false,
                                            );
                                        } else if q_nr
                                            && (replay_opts.max_street != q_opts.max_street
                                                || replay_opts.need_after_hero_fold
                                                    != q_opts.need_after_hero_fold)
                                        {
                                            let sc = aux_scratch.get_or_insert_with(HandScratch::new);
                                            sc.replay_with_opts(hand, rec, ev_slice, q_opts);
                                            batch.eval_replayed_hand_into_fast(
                                                hand,
                                                rec,
                                                cf,
                                                sc,
                                                &mut state,
                                                &mut accs_q[qi as usize],
                                                false,
                                            );
                                        } else {
                                            batch.eval_replayed_hand_into_fast(
                                                hand,
                                                rec,
                                                cf,
                                                &multi.scratch,
                                                &mut state,
                                                &mut accs_q[qi as usize],
                                                false,
                                            );
                                        }
                                    }
                                }
                            }

                            Ok((
                                accs_q,
                                multi,
                                state,
                                matched_q,
                                blk_buf,
                                raw_chunk,
                                hand_order_players,
                                hand_counts,
                                overflow_recs,
                                ev_raw_buf,
                                ev_buf,
                            ))
                        },
                    )
                    .map(|res| res.map(|(accs_q, _, _, _, _, _, _, _, _, _, _)| accs_q))
                    .try_reduce(
                        || vec![vec![StatAccumulator::default(); n_stats]; n_queries],
                        |mut a, b| {
                            for (dq, sq) in a.iter_mut().zip(b.iter()) {
                                for (d, s) in dq.iter_mut().zip(sq.iter()) {
                                    d.merge(s);
                                }
                            }
                            Ok(a)
                        },
                    )
            })?
        };

        let mut out_all = Vec::with_capacity(n_queries);
        for accs in totals_by_query {
            let mut all_ci: HashMap<String, StatResult> =
                HashMap::with_capacity(plain_defs.len() + expr_ids.len());
            for (acc, def) in accs.into_iter().zip(plain_defs.iter()) {
                let res = acc.into_result(def);
                all_ci.insert(res.id.to_ascii_lowercase(), res);
            }
            let mut expr_cache: HashMap<String, Option<f64>> = HashMap::new();
            for eid in &expr_ids {
                let mut visiting = HashSet::new();
                let val = eval_expression_stat(
                    eid,
                    registry,
                    &all_ci,
                    &mut expr_cache,
                    &mut visiting,
                )?;
                all_ci.insert(
                    eid.to_ascii_lowercase(),
                    StatResult::from_expression(eid.clone(), val),
                );
            }
            let mut out = HashMap::with_capacity(stat_ids.len());
            for &sid in stat_ids {
                if let Some(res) = all_ci.get(&sid.to_ascii_lowercase()) {
                    out.insert(sid.to_string(), res.clone());
                }
            }
            out_all.push(out);
        }
        Ok(out_all)
    }
}

// ============================================================================
// Expression AST Evaluation (Strictly Unrounded Intermediates, Honest NO_DATA)
// ============================================================================

pub fn evaluate_expression_formula(
    formula: &str,
    registry: &StatRegistry,
    results_by_lower: &HashMap<String, StatResult>,
) -> Result<Option<f64>> {
    let ast = parse_expression(formula)?;
    let mut cache = HashMap::new();
    let mut visiting = HashSet::new();
    eval_ast(&ast, registry, results_by_lower, &mut cache, &mut visiting)
}

pub(crate) fn eval_expression_stat(
    id: &str,
    registry: &StatRegistry,
    results_by_lower: &HashMap<String, StatResult>,
    cache: &mut HashMap<String, Option<f64>>,
    visiting: &mut HashSet<String>,
) -> Result<Option<f64>> {
    let key = id.to_ascii_lowercase();
    if let Some(&cached) = cache.get(&key) {
        return Ok(cached);
    }
    if visiting.contains(&key) {
        return Err(StatsError::CyclicExpression(id.to_string()));
    }
    let expr_def = registry
        .get_expression(id)
        .ok_or_else(|| StatsError::UnknownStat(id.to_string()))?;
    visiting.insert(key.clone());
    let ast = expr_def.ast()?;
    let val = eval_ast(&ast, registry, results_by_lower, cache, visiting)?;
    visiting.remove(&key);
    cache.insert(key, val);
    Ok(val)
}

fn lookup_stat<'a>(
    id: &str,
    results_by_lower: &'a HashMap<String, StatResult>,
) -> Result<&'a StatResult> {
    results_by_lower
        .get(&id.to_ascii_lowercase())
        .ok_or_else(|| StatsError::UnknownStat(id.to_string()))
}

fn eval_ast(
    ast: &ExprAst,
    registry: &StatRegistry,
    results: &HashMap<String, StatResult>,
    cache: &mut HashMap<String, Option<f64>>,
    visiting: &mut HashSet<String>,
) -> Result<Option<f64>> {
    match ast {
        ExprAst::Const(v) => Ok(if v.is_finite() { Some(*v) } else { None }),
        ExprAst::NoData => Ok(None),
        ExprAst::Value(id) => {
            if let Some(res) = results.get(&id.to_ascii_lowercase()) {
                Ok(res.value)
            } else if registry.get_expression(id).is_some() {
                eval_expression_stat(id, registry, results, cache, visiting)
            } else {
                Err(StatsError::UnknownStat(id.clone()))
            }
        }
        ExprAst::Cases(id) => Ok(Some(lookup_stat(id, results)?.actions as f64)),
        ExprAst::Opps(id) => Ok(Some(lookup_stat(id, results)?.opps as f64)),
        ExprAst::EvTotalNetBb { stat_id, scope } => {
            let r = lookup_stat(stat_id, results)?;
            if r.actions == 0 {
                return Ok(None);
            }
            let v = match scope {
                EvScopeArg::HandTotal => r.ev_net_bb_total,
                EvScopeArg::Node => r.ev_from_node_bb_total,
                EvScopeArg::Street(st) => r.ev_from_street_bb_total[(*st as usize).min(3)],
            };
            Ok(Some(v))
        }
        // Empty-sum identity `0.0` preserves additive compound H2N3 formulas (`EVFromNodeBB(A) / ... + AmountWon(B)`).
        ExprAst::EvFromNodeBb(id) => {
            let r = lookup_stat(id, results)?;
            Ok(Some(r.ev_from_node_bb_total))
        }
        ExprAst::AmountWon(id) => {
            let r = lookup_stat(id, results)?;
            Ok(Some(r.net_bb_total))
        }
        ExprAst::AmountWonCurrency(id) => {
            let r = lookup_stat(id, results)?;
            Ok(Some(r.net_currency_total))
        }
        ExprAst::WonAnyPotCases(id) => Ok(Some(lookup_stat(id, results)?.won_any_pot_cases as f64)),
        ExprAst::WentToSdCases(id) => Ok(Some(lookup_stat(id, results)?.went_to_sd_cases as f64)),
        ExprAst::WonAtSdCases(id) => Ok(Some(lookup_stat(id, results)?.won_at_sd_cases as f64)),
        ExprAst::LostAtSdCases(id) => Ok(Some(lookup_stat(id, results)?.lost_at_sd_cases as f64)),
        ExprAst::IsNoData(a) => {
            let v = eval_ast(a, registry, results, cache, visiting)?;
            Ok(Some(if v.is_none() { 1.0 } else { 0.0 }))
        }
        ExprAst::HasData(a) => {
            let v = eval_ast(a, registry, results, cache, visiting)?;
            Ok(Some(if v.is_some() { 1.0 } else { 0.0 }))
        }
        ExprAst::Neg(a) => Ok(eval_ast(a, registry, results, cache, visiting)?.map(|x| -x)),
        ExprAst::Not(a) => {
            let v = eval_ast(a, registry, results, cache, visiting)?;
            Ok(Some(if v.is_some_and(|x| x != 0.0) { 0.0 } else { 1.0 }))
        }
        ExprAst::Abs(a) => Ok(eval_ast(a, registry, results, cache, visiting)?.map(|x| x.abs())),
        ExprAst::Sqrt(a) => Ok(eval_ast(a, registry, results, cache, visiting)?
            .and_then(|x| if x >= 0.0 { Some(x.sqrt()) } else { None })),
        ExprAst::Pow(a, b) => {
            let Some(av) = eval_ast(a, registry, results, cache, visiting)? else {
                return Ok(None);
            };
            let Some(bv) = eval_ast(b, registry, results, cache, visiting)? else {
                return Ok(None);
            };
            let r = av.powf(bv);
            Ok(if r.is_finite() { Some(r) } else { None })
        }
        ExprAst::BinArith { op, lhs, rhs } => {
            let Some(lv) = eval_ast(lhs, registry, results, cache, visiting)? else {
                return Ok(None);
            };
            let Some(rv) = eval_ast(rhs, registry, results, cache, visiting)? else {
                return Ok(None);
            };
            let res = match op {
                ExprBinOp::Add => lv + rv,
                ExprBinOp::Sub => lv - rv,
                ExprBinOp::Mul => lv * rv,
                ExprBinOp::Div => {
                    if rv == 0.0 {
                        return Ok(None);
                    }
                    lv / rv
                }
            };
            Ok(if res.is_finite() { Some(res) } else { None })
        }
        ExprAst::Cmp { op, lhs, rhs } => {
            let Some(lv) = eval_ast(lhs, registry, results, cache, visiting)? else {
                return Ok(None);
            };
            let Some(rv) = eval_ast(rhs, registry, results, cache, visiting)? else {
                return Ok(None);
            };
            let ok = match op {
                CmpOp::Eq => (lv - rv).abs() <= 1e-12,
                CmpOp::Ne => (lv - rv).abs() > 1e-12,
                CmpOp::Lt => lv < rv,
                CmpOp::Le => lv <= rv,
                CmpOp::Gt => lv > rv,
                CmpOp::Ge => lv >= rv,
            };
            Ok(Some(if ok { 1.0 } else { 0.0 }))
        }
        ExprAst::And(a, b) => {
            let av = eval_ast(a, registry, results, cache, visiting)?;
            if !av.is_some_and(|x| x != 0.0) {
                return Ok(Some(0.0));
            }
            let bv = eval_ast(b, registry, results, cache, visiting)?;
            Ok(Some(if bv.is_some_and(|x| x != 0.0) { 1.0 } else { 0.0 }))
        }
        ExprAst::Or(a, b) => {
            let av = eval_ast(a, registry, results, cache, visiting)?;
            if av.is_some_and(|x| x != 0.0) {
                return Ok(Some(1.0));
            }
            let bv = eval_ast(b, registry, results, cache, visiting)?;
            Ok(Some(if bv.is_some_and(|x| x != 0.0) { 1.0 } else { 0.0 }))
        }
        ExprAst::Min(args) => {
            let mut best: Option<f64> = None;
            for a in args {
                if let Some(v) = eval_ast(a, registry, results, cache, visiting)? {
                    best = Some(best.map_or(v, |cur| cur.min(v)));
                }
            }
            Ok(best)
        }
        ExprAst::Max(args) => {
            let mut best: Option<f64> = None;
            for a in args {
                if let Some(v) = eval_ast(a, registry, results, cache, visiting)? {
                    best = Some(best.map_or(v, |cur| cur.max(v)));
                }
            }
            Ok(best)
        }
        ExprAst::ArgMinIndex(args) => {
            let mut best: Option<(usize, f64)> = None;
            for (idx, a) in args.iter().enumerate() {
                if let Some(v) = eval_ast(a, registry, results, cache, visiting)? {
                    if best.is_none_or(|(_, bv)| v < bv) {
                        best = Some((idx, v));
                    }
                }
            }
            Ok(best.map(|(idx, _)| idx as f64))
        }
        ExprAst::ArgMaxIndex(args) => {
            let mut best: Option<(usize, f64)> = None;
            for (idx, a) in args.iter().enumerate() {
                if let Some(v) = eval_ast(a, registry, results, cache, visiting)? {
                    if best.is_none_or(|(_, bv)| v > bv) {
                        best = Some((idx, v));
                    }
                }
            }
            Ok(best.map(|(idx, _)| idx as f64))
        }
        ExprAst::Coalesce(args) => {
            for a in args {
                if let Some(v) = eval_ast(a, registry, results, cache, visiting)? {
                    return Ok(Some(v));
                }
            }
            Ok(None)
        }
        ExprAst::If {
            cond,
            then_branch,
            else_branch,
        } => {
            let cv = eval_ast(cond, registry, results, cache, visiting)?;
            if cv.is_some_and(|x| x != 0.0) {
                eval_ast(then_branch, registry, results, cache, visiting)
            } else {
                eval_ast(else_branch, registry, results, cache, visiting)
            }
        }
    }
}

#[cfg(test)]
mod ws2_vm_unit_tests {
    use super::*;

    #[test]
    fn exact_preflop_flags_without_replay_guards_seat16_empty_events_pfr_and_dead_sb() {
        let mut hand: HandRec = bytemuck::Zeroable::zeroed();
        hand.bb_units = 10_000;
        hand.event_count = 6;
        let mut p = ZERO_PLAYER_HAND_REC;
        p.starting_stack = 1_000_000;
        p.preflop_flags = pf_flags::VPIP | pf_flags::SAW_FLOP;

        // 1. seat_idx >= 16 must fall back (`None`), never return `acted_pre = true`
        p.seat_idx = 16;
        assert_eq!(exact_preflop_flags_without_replay(&hand, &p, true, false), None);

        // 2. event_count == 0 with pf_flags::VPIP must return `(false, false, false, true)` (NOT acted_pre=true!)
        p.seat_idx = 1;
        hand.event_count = 0;
        assert_eq!(
            exact_preflop_flags_without_replay(&hand, &p, true, false),
            Some((false, false, false, true))
        );

        // 3. `needs_pfr && vpip && !pfr` must fall back (`None`) so non-raising preflop Raise matches VM replay
        hand.event_count = 6;
        assert_eq!(exact_preflop_flags_without_replay(&hand, &p, false, true), None);
        // Without `needs_pfr`, VPIP-only query still takes zero-replay exact fast path
        assert_eq!(
            exact_preflop_flags_without_replay(&hand, &p, false, false),
            Some((true, true, false, true))
        );

        // 4. `DEAD_SB_HAND` on opp-only flag must fall back (`None`)
        p.preflop_flags = pf_flags::RFI_OPP | pf_flags::DEAD_SB_HAND;
        assert_eq!(exact_preflop_flags_without_replay(&hand, &p, false, false), None);
        p.preflop_flags = pf_flags::RFI_OPP;
        assert_eq!(
            exact_preflop_flags_without_replay(&hand, &p, false, false),
            Some((true, false, false, false))
        );
    }
}
