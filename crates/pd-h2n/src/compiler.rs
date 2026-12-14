//! Compiler bridging decoded Hand2Note 3 `FilterEntity` and `ExpressionStatEntity` definitions
//! directly into executable `pd_stats` Bytecode VM definitions (`PlainStatDef`, `ExpressionStatDef`,
//! `StatRegistry`) so ANY imported H2N3 popup evaluates live against a `.pddb` database.

use crate::schema::*;
use crate::xlsx::{MetricKind, PopupEvalContext, StatEvalValue};
use pd_model::{GameFormat, GameType, Position, Street, UNIT_SCALE};
use pd_stats::{
    pos_bit, ActionMask, ArithExpr, CmpOp, ExpressionStatDef, LineAction, LineActor, LineAnchor,
    LinePattern, LineStep, NumericField, PlainStatDef, Pred, QueryFilter, StatRegistry, StatResult,
    StatScope, STRADDLE_POS_BIT,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use thiserror::Error;

// ============================================================================
// Canonical Stat ID Naming & Errors
// ============================================================================

/// Canonical `pd_stats` identifier for an H2N3 `.filter2` / `.filter2l` filter.
#[inline]
pub fn h2n_filter_stat_id(filter_id: i32) -> String {
    format!("h2n_f_{filter_id}")
}

/// Canonical `pd_stats` identifier for an H2N3 `.exst` / `.exstl` expression stat.
#[inline]
pub fn h2n_expr_stat_id(expr_id: i32) -> String {
    format!("h2n_e_{expr_id}")
}

#[derive(Debug, Error)]
pub enum CompileError {
    #[error("empty expression formula for H2N3 expression {id} ({name})")]
    EmptyFormula { id: i32, name: String },
    #[error("failed to parse translated H2N3 expression {id} ({name}): {reason} | translated: {translated}")]
    ExpressionParse {
        id: i32,
        name: String,
        translated: String,
        reason: String,
    },
}

// ============================================================================
// Compilation Diagnostics & Bundle Output
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FilterCompileNotes {
    /// Non-fatal unsupported dynamic/player-type parameters encountered (e.g. `IsReg`/`IsFish`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CompiledH2nFilter {
    pub filter_id: i32,
    pub stat_id: String,
    pub def: PlainStatDef,
    pub notes: FilterCompileNotes,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompilationReport {
    pub filters_compiled: usize,
    pub expressions_compiled: usize,
    pub expressions_empty_stub: usize,
    pub expressions_failed: usize,
    pub filters_with_warnings: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub warning_counts: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_expressions: Vec<(i32, String, String)>,
}

/// Complete compiled bundle for an `ImportedPopup`, ready for `pd_stats::StatEngine::compute`.
#[derive(Debug, Clone)]
pub struct CompiledPopupBundle {
    pub popup_id: String,
    pub popup_name: String,
    pub registry: StatRegistry,
    /// `H2N3 filter_id -> pd_stats stat_id` (`h2n_f_<id>`).
    pub filter_stat_ids: BTreeMap<i32, String>,
    /// `H2N3 expression_id -> pd_stats stat_id` (`h2n_e_<id>`).
    pub expr_stat_ids: BTreeMap<i32, String>,
    /// Per-page list of `pd_stats` stat IDs needed to evaluate that page (deduplicated).
    pub page_stat_ids: Vec<Vec<String>>,
    /// All deduplicated `pd_stats` stat IDs referenced across all pages.
    pub all_stat_ids: Vec<String>,
    /// Per-stat compilation/decode warnings keyed by `pd_stats` stat ID (`h2n_f_<id>`).
    pub stat_warnings: BTreeMap<String, Vec<String>>,
    pub report: CompilationReport,
}

impl CompiledPopupBundle {
    /// Returns `&str` slice suitable for `StatEngine::compute(..., &ids)` for the entire popup.
    pub fn all_stat_id_refs(&self) -> Vec<&str> {
        self.all_stat_ids.iter().map(String::as_str).collect()
    }

    /// Returns `&str` slice suitable for `StatEngine::compute(..., &ids)` for one page index.
    pub fn page_stat_id_refs(&self, page_idx: usize) -> Vec<&str> {
        self.page_stat_ids
            .get(page_idx)
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }
}

// ============================================================================
// Position, Street, Action, Range & BoardTree Translation Helpers
// ============================================================================

/// Converts an H2N3 `Positions` bitmask (`BB=1, SB=2, BTN=4, CO=8, MP2=16, MP1=32, MP=64, UTG2=128, UTG1=256, UTG=512, Straddle=1024`)
/// into a `pd_stats` `HeroPosIn(u16)` bitmask over `pd_model::Position`.
pub fn h2n_pos_mask_to_pd_mask(h2n_mask: u32) -> u16 {
    let mut out = 0u16;
    if (h2n_mask & 1) != 0 {
        out |= pos_bit(Position::Bb);
    }
    if (h2n_mask & 2) != 0 {
        out |= pos_bit(Position::Sb);
    }
    if (h2n_mask & 4) != 0 {
        out |= pos_bit(Position::Btn);
    }
    if (h2n_mask & 8) != 0 {
        out |= pos_bit(Position::Co);
    }
    if (h2n_mask & 16) != 0 {
        // H2N MP2 == HJ
        out |= pos_bit(Position::Hj);
    }
    if (h2n_mask & 32) != 0 {
        // H2N MP1 == LJ
        out |= pos_bit(Position::Lj);
    }
    if (h2n_mask & 64) != 0 {
        // H2N MP (seat 7 from BB) -> Utg2 (MP) in canonical cut-from-left order (disjoint from EP1/EP2!)
        out |= pos_bit(Position::Utg2);
    }
    if (h2n_mask & (128 | 256)) != 0 {
        // H2N UTG2 / UTG1 (seat 8 from BB) -> Utg1 (EP2)
        out |= pos_bit(Position::Utg1);
    }
    if (h2n_mask & 512) != 0 {
        // H2N UTG (seat 9+ from BB) -> Utg (EP1) and 10-max EP
        out |= pos_bit(Position::Ep) | pos_bit(Position::Utg);
    }
    if (h2n_mask & 1024) != 0 {
        // H2N Straddle (bit 10) -> orthogonal straddle position bit
        out |= STRADDLE_POS_BIT;
    }
    out
}

fn h2n_street_to_pd(street: H2nStreet) -> Option<Street> {
    match street {
        H2nStreet::Pre => Some(Street::Preflop),
        H2nStreet::Flop => Some(Street::Flop),
        H2nStreet::Turn => Some(Street::Turn),
        H2nStreet::River => Some(Street::River),
        H2nStreet::Unknown(_) => None,
    }
}

fn street_to_scope(street: Street) -> StatScope {
    match street {
        Street::Preflop => StatScope::Preflop,
        Street::Flop => StatScope::Flop,
        Street::Turn => StatScope::Turn,
        Street::River => StatScope::River,
        _ => StatScope::AnyDecision,
    }
}

fn h2n_action_to_mask(act: H2nActionType) -> ActionMask {
    match act {
        H2nActionType::Fold => ActionMask::FOLD,
        H2nActionType::Call => ActionMask::CALL,
        H2nActionType::Raise => ActionMask::RAISE,
        H2nActionType::Check => ActionMask::CHECK,
        H2nActionType::Bet => ActionMask::BET,
        H2nActionType::Unknown(_) => ActionMask::ANY,
    }
}

fn h2n_action_to_line_action(act: H2nActionType) -> Option<LineAction> {
    match act {
        H2nActionType::Call => Some(LineAction::Call),
        H2nActionType::Raise => Some(LineAction::Raise),
        H2nActionType::Check => Some(LineAction::Check),
        H2nActionType::Bet => Some(LineAction::Bet),
        H2nActionType::Fold => Some(LineAction::Fold),
        H2nActionType::Unknown(_) => Some(LineAction::Any),
    }
}

fn simplify_and(mut preds: Vec<Pred>) -> Pred {
    let mut flat = Vec::with_capacity(preds.len());
    for p in preds.drain(..) {
        match p {
            Pred::True => {}
            Pred::False => return Pred::False,
            Pred::And(inner) => flat.extend(inner),
            other => flat.push(other),
        }
    }
    match flat.len() {
        0 => Pred::True,
        1 => flat.pop().unwrap(),
        _ => Pred::And(flat),
    }
}

fn simplify_or(mut preds: Vec<Pred>) -> Pred {
    let mut flat = Vec::with_capacity(preds.len());
    for p in preds.drain(..) {
        match p {
            Pred::False => {}
            Pred::True => return Pred::True,
            Pred::Or(inner) => flat.extend(inner),
            other => flat.push(other),
        }
    }
    match flat.len() {
        0 => Pred::False,
        1 => flat.pop().unwrap(),
        _ => Pred::Or(flat),
    }
}

/// Builds the exact M-ratio denominator expression in big blinds: `SbBb + OneBb + NPlayers * AnteBb`.
fn m_ratio_denom_expr() -> ArithExpr {
    ArithExpr::Add(
        Box::new(ArithExpr::Add(
            Box::new(ArithExpr::Field(NumericField::SbBb)),
            Box::new(ArithExpr::Field(NumericField::OneBb)),
        )),
        Box::new(ArithExpr::Mul(
            Box::new(ArithExpr::Field(NumericField::NPlayers)),
            Box::new(ArithExpr::Field(NumericField::AnteBb)),
        )),
    )
}

fn div_expr(num: NumericField, den: ArithExpr) -> ArithExpr {
    ArithExpr::Div(Box::new(ArithExpr::Field(num)), Box::new(den))
}

fn cmp_expr(lhs: ArithExpr, op: CmpOp, value: f64) -> Pred {
    Pred::ArithCmp {
        lhs,
        op,
        rhs: ArithExpr::Const(value),
    }
}

/// Compiles an H2N3 169-hand `PreflopRange` bool array into `Pred::Combo169In([u64; 3])`.
/// Verified 1:1 index parity: `0=AA, 1=AKs, 13=AKo, 14=KK, 28=QQ, 42=JJ, ..., 168=22`.
pub fn compile_preflop_range_169(range: &[bool]) -> Option<Pred> {
    if range.len() != 169 || range.iter().all(|&b| b) {
        return None;
    }
    let mut mask = [0u64; 3];
    for (idx, &selected) in range.iter().enumerate() {
        if selected {
            mask[idx >> 6] |= 1u64 << (idx & 63);
        }
    }
    Some(Pred::Combo169In(mask))
}

const MAX_BOARD_TREE_DEPTH: usize = 64;

fn board_tree_has_hand_mask_depth(node: &BoardTreeNode, depth: usize) -> bool {
    if depth > MAX_BOARD_TREE_DEPTH {
        return false;
    }
    match node {
        BoardTreeNode::Predicate {
            hand_flop,
            hand_turn,
            hand_river,
            ..
        } => {
            hand_flop.is_some_and(|v| v != 0)
                || hand_turn.is_some_and(|v| v != 0)
                || hand_river.is_some_and(|v| v != 0)
        }
        BoardTreeNode::Group { items } => items
            .iter()
            .any(|it| board_tree_has_hand_mask_depth(it, depth + 1)),
        BoardTreeNode::Operator { .. } => false,
    }
}

/// Splits an H2N3 `BoardTreeNode` into `(board_only_preds, hand_strength_preds)` so public board
/// texture filters remain opportunity-side while private Hero hand-strength conditions become the
/// H2N3 action-side predicate (matching `HandStrengthFilter.ContainsHandStrengthConditions`).
fn split_board_tree(node: &BoardTreeNode) -> (Vec<Pred>, Vec<Pred>) {
    split_board_tree_depth(node, 0)
}

fn split_board_tree_depth(node: &BoardTreeNode, depth: usize) -> (Vec<Pred>, Vec<Pred>) {
    if depth > MAX_BOARD_TREE_DEPTH {
        return (Vec::new(), Vec::new());
    }
    match node {
        BoardTreeNode::Predicate {
            hand_flop,
            hand_turn,
            hand_river,
            board_flop,
            board_turn,
            board_river,
        } => {
            let mut board_parts = Vec::new();
            let mut hand_parts = Vec::new();
            if let Some(m) = hand_flop.filter(|&v| v != 0) {
                hand_parts.push(Pred::H2nHandMask {
                    street: Street::Flop,
                    mask: m,
                });
            }
            if let Some(m) = hand_turn.filter(|&v| v != 0) {
                hand_parts.push(Pred::H2nHandMask {
                    street: Street::Turn,
                    mask: m,
                });
            }
            if let Some(m) = hand_river.filter(|&v| v != 0) {
                hand_parts.push(Pred::H2nHandMask {
                    street: Street::River,
                    mask: m,
                });
            }
            if let Some(m) = board_flop.filter(|&v| v != 0) {
                board_parts.push(Pred::H2nFlopBoardMask(m));
            }
            if let Some(m) = board_turn.filter(|&v| v != 0) {
                board_parts.push(Pred::H2nTurnBoardMask(m));
            }
            if let Some(m) = board_river.filter(|&v| v != 0) {
                board_parts.push(Pred::H2nRiverBoardMask(m));
            }
            (board_parts, hand_parts)
        }
        BoardTreeNode::Group { items } => {
            let only_and_ops = items.iter().all(|it| match it {
                BoardTreeNode::Operator { op } => {
                    matches!(op, HandStrengthOperator::And | HandStrengthOperator::Unknown(_))
                }
                _ => true,
            });
            if only_and_ops {
                let mut board_parts = Vec::new();
                let mut hand_parts = Vec::new();
                for it in items {
                    if matches!(it, BoardTreeNode::Operator { .. }) {
                        continue;
                    }
                    let (bp, hp) = split_board_tree_depth(it, depth + 1);
                    board_parts.extend(bp);
                    hand_parts.extend(hp);
                }
                (board_parts, hand_parts)
            } else if let Some(compiled) = compile_board_tree_depth(node, depth) {
                if board_tree_has_hand_mask_depth(node, depth) {
                    (Vec::new(), vec![compiled])
                } else {
                    (vec![compiled], Vec::new())
                }
            } else {
                (Vec::new(), Vec::new())
            }
        }
        BoardTreeNode::Operator { .. } => (Vec::new(), Vec::new()),
    }
}

/// Recursively compiles an H2N3 `BoardTreeNode` (`Group` / `Predicate` / `Operator`) into exact `Pred`
/// using native H2N3 `RelevantFlopType` / `RelevantTurnType` / `RelevantRiverType` / `RelevantHandValue` bitmasks.
pub fn compile_board_tree(node: &BoardTreeNode) -> Option<Pred> {
    compile_board_tree_depth(node, 0)
}

fn compile_board_tree_depth(node: &BoardTreeNode, depth: usize) -> Option<Pred> {
    if depth > MAX_BOARD_TREE_DEPTH {
        return None;
    }
    match node {
        BoardTreeNode::Predicate {
            hand_flop,
            hand_turn,
            hand_river,
            board_flop,
            board_turn,
            board_river,
        } => {
            let mut parts = Vec::new();
            if let Some(m) = hand_flop.filter(|&v| v != 0) {
                parts.push(Pred::H2nHandMask {
                    street: Street::Flop,
                    mask: m,
                });
            }
            if let Some(m) = hand_turn.filter(|&v| v != 0) {
                parts.push(Pred::H2nHandMask {
                    street: Street::Turn,
                    mask: m,
                });
            }
            if let Some(m) = hand_river.filter(|&v| v != 0) {
                parts.push(Pred::H2nHandMask {
                    street: Street::River,
                    mask: m,
                });
            }
            if let Some(m) = board_flop.filter(|&v| v != 0) {
                parts.push(Pred::H2nFlopBoardMask(m));
            }
            if let Some(m) = board_turn.filter(|&v| v != 0) {
                parts.push(Pred::H2nTurnBoardMask(m));
            }
            if let Some(m) = board_river.filter(|&v| v != 0) {
                parts.push(Pred::H2nRiverBoardMask(m));
            }
            if parts.is_empty() {
                None
            } else {
                Some(simplify_and(parts))
            }
        }
        BoardTreeNode::Group { items } => {
            // In H2N3, items alternate operands and infix/unary operators: [A, op, B, op, C...]
            // Consecutive operators (e.g., [A, Or, Not, B]) compose into OrNot instead of overwriting.
            let mut acc: Option<Pred> = None;
            let mut pending_op = HandStrengthOperator::And;
            let mut has_pending_op = false;
            for item in items {
                match item {
                    BoardTreeNode::Operator { op } => {
                        pending_op = if has_pending_op {
                            match (pending_op, *op) {
                                (HandStrengthOperator::Or, HandStrengthOperator::Not) => {
                                    HandStrengthOperator::OrNot
                                }
                                (HandStrengthOperator::And, HandStrengthOperator::Not) => {
                                    HandStrengthOperator::AndNot
                                }
                                (HandStrengthOperator::OrNot, HandStrengthOperator::Not) => {
                                    HandStrengthOperator::Or
                                }
                                (HandStrengthOperator::AndNot, HandStrengthOperator::Not) => {
                                    HandStrengthOperator::And
                                }
                                (HandStrengthOperator::Not, HandStrengthOperator::Not) => {
                                    HandStrengthOperator::And
                                }
                                (_, next) => next,
                            }
                        } else {
                            *op
                        };
                        has_pending_op = true;
                    }
                    other => {
                        let Some(rhs) = compile_board_tree_depth(other, depth + 1) else {
                            continue;
                        };
                        acc = Some(match acc {
                            None => match pending_op {
                                HandStrengthOperator::Not
                                | HandStrengthOperator::AndNot
                                | HandStrengthOperator::OrNot => Pred::not(rhs),
                                _ => rhs,
                            },
                            Some(lhs) => match pending_op {
                                HandStrengthOperator::Or => simplify_or(vec![lhs, rhs]),
                                HandStrengthOperator::And | HandStrengthOperator::Unknown(_) => {
                                    simplify_and(vec![lhs, rhs])
                                }
                                HandStrengthOperator::Not | HandStrengthOperator::AndNot => {
                                    simplify_and(vec![lhs, Pred::not(rhs)])
                                }
                                HandStrengthOperator::OrNot => {
                                    simplify_or(vec![lhs, Pred::not(rhs)])
                                }
                            },
                        });
                        pending_op = HandStrengthOperator::And;
                        has_pending_op = false;
                    }
                }
            }
            acc
        }
        BoardTreeNode::Operator { .. } => None,
    }
}

// ============================================================================
// Hand-Level (`HandOptions` f4) Compilation
// ============================================================================

fn compile_hand_options(
    options: &[HandOptionParam],
    notes: &mut FilterCompileNotes,
) -> (Vec<Pred>, Option<QueryFilter>) {
    let mut preds = Vec::new();
    let mut qf = QueryFilter::new();
    let mut has_qf = false;

    for opt in options {
        let v = opt.value;
        if !v.is_finite() {
            let oname = opt.name.as_deref().unwrap_or("option");
            notes
                .warnings
                .push(format!("non_finite:hand_option:p{}({oname})", opt.id));
            continue;
        }
        match opt.id {
            0 => {
                // BBLeft
                preds.push(Pred::cmp_field(NumericField::BbUnits, CmpOp::Ge, v));
                qf.min_bb_units = Some((v * UNIT_SCALE as f64).round() as i64);
                has_qf = true;
            }
            1 => {
                // BBRight
                preds.push(Pred::cmp_field(NumericField::BbUnits, CmpOp::Le, v));
                qf.max_bb_units = Some((v * UNIT_SCALE as f64).round() as i64);
                has_qf = true;
            }
            2 => preds.push(Pred::HeroPosIn(pos_bit(Position::Bb))), // HeroOnBb
            3 => preds.push(Pred::HeroPosIn(pos_bit(Position::Sb))), // HeroOnSB
            4 => preds.push(Pred::HeroPosIn(
                pos_bit(Position::Sb) | pos_bit(Position::Bb),
            )), // HeroOnSBOrBB
            5 | 6 => {
                // ChipsumLeft / ChipsumRight (total table chips in play)
                notes.warnings.push(format!("hand_option:p{}(Chipsum)", opt.id));
            }
            7 => {
                // PlayersInHandLeft
                preds.push(Pred::cmp_field(NumericField::NPlayers, CmpOp::Ge, v));
                qf.min_players = Some(v.clamp(0.0, 255.0) as u8);
                has_qf = true;
            }
            8 => {
                // PlayersInHandRight
                preds.push(Pred::cmp_field(NumericField::NPlayers, CmpOp::Le, v));
                qf.max_players = Some(v.clamp(0.0, 255.0) as u8);
                has_qf = true;
            }
            9 => {
                // IsZoom
                qf = qf.with_game_format(GameFormat::SnapZoom);
                has_qf = true;
            }
            10 => {
                // AnteLeft (ante in currency/chips = AnteBb * BbUnits)
                preds.push(cmp_expr(
                    ArithExpr::Mul(
                        Box::new(ArithExpr::Field(NumericField::AnteBb)),
                        Box::new(ArithExpr::Field(NumericField::BbUnits)),
                    ),
                    CmpOp::Ge,
                    v,
                ));
            }
            11 => {
                // AnteRight
                preds.push(cmp_expr(
                    ArithExpr::Mul(
                        Box::new(ArithExpr::Field(NumericField::AnteBb)),
                        Box::new(ArithExpr::Field(NumericField::BbUnits)),
                    ),
                    CmpOp::Le,
                    v,
                ));
            }
            12..=16 | 23 | 24 => {
                let name = opt.name.as_deref().unwrap_or("unknown");
                notes
                    .warnings
                    .push(format!("hand_option:p{}({name})", opt.id));
            }
            17 => {
                // PlayersPosition (bitmask)
                if v.is_finite() && v >= 0.0 {
                    let h2n_mask = v as u32;
                    let pd_mask = h2n_pos_mask_to_pd_mask(h2n_mask);
                    if pd_mask != 0 {
                        preds.push(Pred::HeroPosIn(pd_mask));
                    } else if (h2n_mask & 0x7FF) != 0 {
                        preds.push(Pred::False);
                    }
                }
            }
            18 | 19 => {
                // BBHiddenRight / BuyInHiddenRight
                if opt.id == 19 {
                    qf.max_buyin_cents = Some((v * 100.0).round() as i32);
                    has_qf = true;
                }
            }
            20 => preds.push(Pred::cmp_field(NumericField::StraddleBb, CmpOp::Gt, 0.0)), // HasStraddle
            21 => preds.push(Pred::cmp_field(NumericField::StraddleBb, CmpOp::Eq, 0.0)), // HasNoStraddle
            22 => preds.push(Pred::HeroPosIn(STRADDLE_POS_BIT)), // HeroOnStraddle
            25 => {
                qf = qf.with_game_type(GameType::Plo4);
                has_qf = true;
            }
            26 => {
                qf = qf.with_game_type(GameType::Nlh);
                has_qf = true;
            }
            27 => {
                qf = qf.with_game_type(GameType::ShortDeck);
                has_qf = true;
            }
            28 => {
                qf = qf.with_game_type(GameType::Plo5);
                has_qf = true;
            }
            other => {
                notes.warnings.push(format!("hand_option:p{other}"));
            }
        }
    }

    (preds, if has_qf { Some(qf) } else { None })
}

// ============================================================================
// Action-Level (`ActionInFilter` + All 93 `ActionParameters`) Compilation
// ============================================================================

/// Converts a preceding (context/history) `ActionInFilter` step into a `pd_stats::LineStep`.
/// `is_prior_street == true` for completed streets before the scoring street (enables `p1`/`p4`
/// end-of-street checks); `false` for same-street prefix actions before Hero's scoring decision.
fn compile_history_step(
    act: &ActionInFilter,
    street: Street,
    is_prior_street: bool,
    player_slot_map: &mut HashMap<i32, u8>,
    mut hero_extra_preds: Option<&mut Vec<Pred>>,
    notes: &mut FilterCompileNotes,
) -> Option<LineStep> {
    let line_act = h2n_action_to_line_action(act.action_type)?;
    let actor = if act.is_players_action {
        LineActor::Hero
    } else if let Some(pid) = act.player_id.filter(|&id| id > 0) {
        let next_idx = player_slot_map.len().min(15) as u8;
        let slot = *player_slot_map.entry(pid).or_insert(next_idx);
        LineActor::OppVar(slot)
    } else {
        LineActor::AnyOpp
    };

    let mut step = LineStep::simple(actor, line_act);
    step.street = Some(street);

    if let Some(pmask) = act.positions_mask {
        let pd_mask = h2n_pos_mask_to_pd_mask(pmask);
        if pd_mask != 0 {
            step.position_mask = Some(pd_mask);
        } else if (pmask & 0x7FF) != 0 {
            // Non-zero seat mask that maps to no valid seat must never silently match all seats.
            step.position_mask = Some(0);
        }
    }

    for p in &act.params {
        let v = p.value;
        if !v.is_finite() {
            let pname = p.name.as_deref().unwrap_or("param");
            notes
                .warnings
                .push(format!("non_finite:action_param:p{}({pname})", p.id));
            continue;
        }
        match p.id {
            0 => step.first_on_street = true,
            1 if is_prior_street => step.last_nonfold_on_street = true,
            2 => step.is_ip_all = true,
            79 => step.is_ip_vpiped = true,
            3 => step.first_for_actor = true,
            4 if is_prior_street => step.last_for_actor = true,
            5 => step.min_amount_bb_x100 = Some((v * 100.0).round() as i32),
            6 => step.max_amount_bb_x100 = Some((v * 100.0).round() as i32),
            7 => step.min_size_bp = Some((v * 10_000.0).round() as i64),
            8 => step.max_size_bp = Some((v * 10_000.0).round() as i64 + 1),
            9 => step.min_size_init_pot_bp = Some((v * 10_000.0).round() as i64),
            10 => step.max_size_init_pot_bp = Some((v * 10_000.0).round() as i64),
            13 => step.min_size_prev_bp = Some((v * 10_000.0).round() as i64),
            14 => step.max_size_prev_bp = Some((v * 10_000.0).round() as i64),
            20 => step.min_own_stack_bb_x100 = Some((v * 100.0).round() as i32),
            21 => step.max_own_stack_bb_x100 = Some((v * 100.0).round() as i32),
            24 => step.min_eff_stack_bb_x100 = Some((v * 100.0).round() as i32),
            25 => step.max_eff_stack_bb_x100 = Some((v * 100.0).round() as i32),
            34 => step.allin = Some(true),
            35 => step.allin = Some(false),
            75 => step.is_oop_all = true,
            80 => step.is_oop_vpiped = true,
            76 => step.min_bet_to_eff_bp = Some((v * 10_000.0).round() as i64),
            77 => step.max_bet_to_eff_bp = Some((v * 10_000.0).round() as i64),
            78 => step.first_raise_on_street = true,
            88 => step.posted_straddle = Some(true),
            89 => step.posted_straddle = Some(false),
            90 => step.is_limp = true,
            91 => step.is_not_limp = true,
            15 if act.is_players_action => {
                if let Some(extra) = hero_extra_preds.as_deref_mut() {
                    extra.push(Pred::IsHeroByNickname);
                }
            }
            46 if act.is_players_action => {
                if let Some(extra) = hero_extra_preds.as_deref_mut() {
                    extra.push(Pred::not(Pred::IsHeroByNickname));
                }
            }
            15 | 36 | 37 | 38 | 43 | 45 | 46 => {
                let pname = p.name.as_deref().unwrap_or("player_type");
                notes.warnings.push(format!("action_param:p{}({pname})", p.id));
            }
            1 | 4 => {}
            other => {
                let pname = p.name.as_deref().unwrap_or("unsupported");
                notes.warnings.push(format!("history_param:p{other}({pname})"));
            }
        }
    }

    if !act.stat_ranges.is_empty() {
        notes
            .warnings
            .push(format!("stat_ranges:{} filters", act.stat_ranges.len()));
    }

    Some(step)
}

/// Splits the scoring Hero `ActionInFilter` into `(opportunity_preds, action_preds)` handling
/// all 93 `ActionParameters`, position mask, and implicit H2N3 action legality rules.
fn compile_scoring_hero_action(
    act: &ActionInFilter,
    street: Street,
    notes: &mut FilterCompileNotes,
) -> (Vec<Pred>, Vec<Pred>) {
    let mut opp = Vec::new();
    let mut act_preds = Vec::new();

    // Action type
    act_preds.push(Pred::ActionIs(h2n_action_to_mask(act.action_type)));

    // Position mask on Hero action -> opportunity fact
    if let Some(pmask) = act.positions_mask {
        let pd_mask = h2n_pos_mask_to_pd_mask(pmask);
        if pd_mask != 0 {
            opp.push(Pred::HeroPosIn(pd_mask));
        } else if (pmask & 0x7FF) != 0 {
            opp.push(Pred::False);
        }
    }

    let has_param = |id: i32| act.params.iter().any(|p| p.id == id);

    // Implicit H2N3 opportunity legality rules:
    match act.action_type {
        H2nActionType::Raise => {
            if street != Street::Preflop {
                // On postflop, Raise is only legal when facing a bet (`to_call > 0`)!
                opp.push(Pred::cmp_field(NumericField::ToCallBb, CmpOp::Gt, 0.0));
            }
            if has_param(35) {
                // ExcludeAllin raise requires non-allin raise availability
                opp.push(Pred::NaiRaiseAvail);
            } else {
                opp.push(Pred::RaiseAvail);
            }
        }
        H2nActionType::Bet => {
            opp.push(Pred::NoRaiseBeforeOnStreet);
            opp.push(Pred::cmp_field(NumericField::ToCallBb, CmpOp::Eq, 0.0));
        }
        H2nActionType::Check => {
            opp.push(Pred::cmp_field(NumericField::ToCallBb, CmpOp::Eq, 0.0));
        }
        H2nActionType::Fold => {
            // On postflop, Fold requires facing a bet (`to_call > 0`).
            // On preflop, H2N3 excludes BB Check (`to_call == 0 && Action == Check`) from Fold
            // opportunities, while counting facing a bet (`to_call > 0`) OR BB raising limpers
            // (`to_call == 0 && Action != Check`) — verified on `pu_Fold BB` and `pu_Fold_vsOL+nC BB`.
            if street != Street::Preflop {
                opp.push(Pred::cmp_field(NumericField::ToCallBb, CmpOp::Gt, 0.0));
            } else {
                opp.push(Pred::or(vec![
                    Pred::cmp_field(NumericField::ToCallBb, CmpOp::Gt, 0.0),
                    Pred::not(Pred::ActionIs(ActionMask::CHECK)),
                ]));
            }
        }
        H2nActionType::Call => {
            opp.push(Pred::cmp_field(NumericField::ToCallBb, CmpOp::Gt, 0.0));
        }
        H2nActionType::Unknown(_) => {}
    }

    let is_call = act.action_type == H2nActionType::Call;
    let is_bet_or_raise = matches!(act.action_type, H2nActionType::Bet | H2nActionType::Raise);
    let has_excl_allin = has_param(35);
    let amt_field = match act.action_type {
        H2nActionType::Raise => NumericField::EffectiveTotalStreetBetBb,
        H2nActionType::Call => NumericField::CallAmountBb,
        _ => NumericField::EffectiveAmountBb,
    };

    for p in &act.params {
        let v = p.value;
        if !v.is_finite() {
            let pname = p.name.as_deref().unwrap_or("param");
            notes
                .warnings
                .push(format!("non_finite:action_param:p{}({pname})", p.id));
            continue;
        }
        match p.id {
            // Order & position flags (opportunity-side)
            0 => {
                // IsFirstNonFoldActionOnStreet
                if street == Street::Preflop {
                    opp.push(Pred::Unopened);
                } else {
                    opp.push(Pred::NoRaiseBeforeOnStreet);
                    opp.push(Pred::cmp_field(NumericField::NChecked, CmpOp::Eq, 0.0));
                    opp.push(Pred::cmp_field(NumericField::NCallers, CmpOp::Eq, 0.0));
                }
            }
            1 => act_preds.push(Pred::LastNonFoldActionOnStreet),
            2 => opp.push(Pred::IsIpAll),
            79 => opp.push(Pred::IsIpVpiped),
            3 => opp.push(Pred::not(Pred::HeroActedBeforeOnStreet)),
            4 => act_preds.push(Pred::HeroLastActionOnStreet),
            75 => opp.push(Pred::IsOopAll),
            80 => opp.push(Pred::IsOopVpiped),

            // Sizing parameters (for Call: opportunity-side because call size is fixed before acting;
            // for Bet/Raise: action-side + feasibility lower bound on effective stack in opportunity!)
            5 => {
                if is_call {
                    opp.push(Pred::cmp_field(NumericField::CallAmountBb, CmpOp::Ge, v));
                } else {
                    act_preds.push(Pred::cmp_field(amt_field, CmpOp::Ge, v));
                    if act.action_type == H2nActionType::Raise {
                        let op = if has_excl_allin { CmpOp::Gt } else { CmpOp::Ge };
                        opp.push(Pred::cmp_field(NumericField::EffTotalStreetStackBb, op, v));
                    } else if act.action_type == H2nActionType::Bet {
                        let op = if has_excl_allin { CmpOp::Gt } else { CmpOp::Ge };
                        opp.push(Pred::cmp_field(NumericField::EffStackAtDecisionBb, op, v));
                    }
                }
            }
            6 => {
                if is_call {
                    opp.push(Pred::cmp_field(NumericField::CallAmountBb, CmpOp::Le, v));
                } else {
                    act_preds.push(Pred::cmp_field(amt_field, CmpOp::Le, v));
                    if act.action_type == H2nActionType::Raise {
                        if has_excl_allin {
                            opp.push(Pred::cmp_field(NumericField::MinRaiseToBb, CmpOp::Le, v));
                        } else {
                            opp.push(Pred::ArithCmp {
                                lhs: ArithExpr::Min(
                                    Box::new(ArithExpr::Field(NumericField::MinRaiseToBb)),
                                    Box::new(ArithExpr::Field(NumericField::EffTotalStreetStackBb)),
                                ),
                                op: CmpOp::Le,
                                rhs: ArithExpr::Const(v),
                            });
                        }
                    }
                }
            }
            7 => {
                if is_call {
                    opp.push(Pred::cmp_field(
                        NumericField::CallSizeToPotBp,
                        CmpOp::Ge,
                        v * 10_000.0,
                    ));
                } else {
                    act_preds.push(Pred::cmp_field(
                        NumericField::SizeToPotBp,
                        CmpOp::Ge,
                        v * 10_000.0,
                    ));
                    if is_bet_or_raise && v > 0.0 {
                        let op = if has_excl_allin { CmpOp::Gt } else { CmpOp::Ge };
                        opp.push(Pred::ArithCmp {
                            lhs: ArithExpr::Field(NumericField::EffStackAtDecisionBb),
                            op,
                            rhs: ArithExpr::Mul(
                                Box::new(ArithExpr::Const(v)),
                                Box::new(ArithExpr::Field(NumericField::PotBeforeBb)),
                            ),
                        });
                    }
                }
            }
            8 => {
                if is_call {
                    opp.push(Pred::cmp_field(
                        NumericField::CallSizeToPotBp,
                        CmpOp::Le,
                        v * 10_000.0,
                    ));
                } else {
                    act_preds.push(Pred::cmp_field(
                        NumericField::SizeToPotBp,
                        CmpOp::Le,
                        v * 10_000.0,
                    ));
                }
            }
            9 => {
                if is_call {
                    opp.push(Pred::cmp_field(
                        NumericField::CallSizeToInitialPotBp,
                        CmpOp::Ge,
                        v * 10_000.0,
                    ));
                } else {
                    act_preds.push(Pred::cmp_field(
                        NumericField::SizeToInitialPotBp,
                        CmpOp::Ge,
                        v * 10_000.0,
                    ));
                    if is_bet_or_raise && v > 0.0 {
                        let op = if has_excl_allin { CmpOp::Gt } else { CmpOp::Ge };
                        opp.push(Pred::ArithCmp {
                            lhs: ArithExpr::Field(NumericField::EffStackAtDecisionBb),
                            op,
                            rhs: ArithExpr::Mul(
                                Box::new(ArithExpr::Const(v)),
                                Box::new(ArithExpr::Field(NumericField::StreetInitialPotBb)),
                            ),
                        });
                    }
                }
            }
            10 => {
                if is_call {
                    opp.push(Pred::cmp_field(
                        NumericField::CallSizeToInitialPotBp,
                        CmpOp::Le,
                        v * 10_000.0,
                    ));
                } else {
                    act_preds.push(Pred::cmp_field(
                        NumericField::SizeToInitialPotBp,
                        CmpOp::Le,
                        v * 10_000.0,
                    ));
                }
            }
            11 => {
                let pr = cmp_expr(div_expr(amt_field, m_ratio_denom_expr()), CmpOp::Ge, v);
                if is_call {
                    opp.push(pr);
                } else {
                    act_preds.push(pr);
                }
            }
            12 => {
                let pr = cmp_expr(div_expr(amt_field, m_ratio_denom_expr()), CmpOp::Le, v);
                if is_call {
                    opp.push(pr);
                } else {
                    act_preds.push(pr);
                }
            }
            13 => act_preds.push(Pred::cmp_field(NumericField::RaiseMultipleX, CmpOp::Ge, v)),
            14 => act_preds.push(Pred::cmp_field(NumericField::RaiseMultipleX, CmpOp::Le, v)),
            76 => {
                let num = if is_call {
                    NumericField::CallAmountBb
                } else {
                    NumericField::EffectiveAmountBb
                };
                let pr = cmp_expr(
                    div_expr(num, ArithExpr::Field(NumericField::EffStackAtDecisionBb)),
                    CmpOp::Ge,
                    v,
                );
                if is_call {
                    opp.push(pr);
                } else {
                    act_preds.push(pr);
                }
            }
            77 => {
                let num = if is_call {
                    NumericField::CallAmountBb
                } else {
                    NumericField::EffectiveAmountBb
                };
                let pr = cmp_expr(
                    div_expr(num, ArithExpr::Field(NumericField::EffStackAtDecisionBb)),
                    CmpOp::Le,
                    v,
                );
                if is_call {
                    opp.push(pr);
                } else {
                    act_preds.push(pr);
                    if act.action_type == H2nActionType::Raise {
                        // A raise capped by `<= v * eff_stack` is only a legal opportunity when even the
                        // minimum raise does not already exceed `v * EffTotalStreetStackBb`.
                        let min_raise_expr = if has_excl_allin {
                            ArithExpr::Field(NumericField::MinRaiseToBb)
                        } else {
                            ArithExpr::Min(
                                Box::new(ArithExpr::Field(NumericField::MinRaiseToBb)),
                                Box::new(ArithExpr::Field(NumericField::EffTotalStreetStackBb)),
                            )
                        };
                        opp.push(Pred::ArithCmp {
                            lhs: min_raise_expr,
                            op: CmpOp::Le,
                            rhs: ArithExpr::Mul(
                                Box::new(ArithExpr::Const(v)),
                                Box::new(ArithExpr::Field(NumericField::EffTotalStreetStackBb)),
                            ),
                        });
                    } else if act.action_type == H2nActionType::Bet {
                        let min_bet_expr = if has_excl_allin {
                            ArithExpr::Const(1.0)
                        } else {
                            ArithExpr::Min(
                                Box::new(ArithExpr::Const(1.0)),
                                Box::new(ArithExpr::Field(NumericField::EffStackAtDecisionBb)),
                            )
                        };
                        opp.push(Pred::ArithCmp {
                            lhs: min_bet_expr,
                            op: CmpOp::Le,
                            rhs: ArithExpr::Mul(
                                Box::new(ArithExpr::Const(v)),
                                Box::new(ArithExpr::Field(NumericField::EffStackAtDecisionBb)),
                            ),
                        });
                    }
                }
            }

            // Pot & 4 canonical stack concepts (opportunity-side)
            16 => opp.push(Pred::cmp_field(NumericField::PotBeforeBb, CmpOp::Ge, v)),
            17 => opp.push(Pred::cmp_field(NumericField::PotBeforeBb, CmpOp::Le, v)),
            18 => opp.push(cmp_expr(
                div_expr(
                    NumericField::OwnStackBb,
                    ArithExpr::Field(NumericField::StreetInitialPotBb),
                ),
                CmpOp::Ge,
                v,
            )),
            19 => opp.push(cmp_expr(
                div_expr(
                    NumericField::OwnStackBb,
                    ArithExpr::Field(NumericField::StreetInitialPotBb),
                ),
                CmpOp::Le,
                v,
            )),
            20 => opp.push(Pred::cmp_field(NumericField::OwnStackBb, CmpOp::Ge, v)),
            21 => opp.push(Pred::cmp_field(NumericField::OwnStackBb, CmpOp::Le, v)),
            22 => opp.push(cmp_expr(
                div_expr(NumericField::OwnStackBb, m_ratio_denom_expr()),
                CmpOp::Ge,
                v,
            )),
            23 => opp.push(cmp_expr(
                div_expr(NumericField::OwnStackBb, m_ratio_denom_expr()),
                CmpOp::Le,
                v,
            )),
            24 => opp.push(Pred::cmp_field(
                NumericField::EffTotalStreetStackBb,
                CmpOp::Ge,
                v,
            )),
            25 => opp.push(Pred::cmp_field(
                NumericField::EffTotalStreetStackBb,
                CmpOp::Le,
                v,
            )),
            26 => opp.push(cmp_expr(
                div_expr(NumericField::EffTotalStreetStackBb, m_ratio_denom_expr()),
                CmpOp::Ge,
                v,
            )),
            27 => opp.push(cmp_expr(
                div_expr(NumericField::EffTotalStreetStackBb, m_ratio_denom_expr()),
                CmpOp::Le,
                v,
            )),
            28 => opp.push(Pred::cmp_field(NumericField::StreetInitialSpr, CmpOp::Ge, v)),
            29 => opp.push(Pred::cmp_field(NumericField::StreetInitialSpr, CmpOp::Le, v)),
            30 => opp.push(cmp_expr(
                div_expr(
                    NumericField::EffStackAtDecisionBb,
                    ArithExpr::Field(NumericField::FacingBetBb),
                ),
                CmpOp::Ge,
                v,
            )),
            31 => opp.push(cmp_expr(
                div_expr(
                    NumericField::EffStackAtDecisionBb,
                    ArithExpr::Field(NumericField::FacingBetBb),
                ),
                CmpOp::Le,
                v,
            )),
            32 => opp.push(Pred::cmp_field(NumericField::Spr, CmpOp::Ge, v)),
            33 => opp.push(Pred::cmp_field(NumericField::Spr, CmpOp::Le, v)),
            39 => opp.push(Pred::cmp_field(
                NumericField::EffTotalStreetVpipedBb,
                CmpOp::Ge,
                v,
            )),
            40 => opp.push(Pred::cmp_field(
                NumericField::EffTotalStreetVpipedBb,
                CmpOp::Le,
                v,
            )),
            41 => opp.push(cmp_expr(
                div_expr(NumericField::EffTotalStreetVpipedBb, m_ratio_denom_expr()),
                CmpOp::Ge,
                v,
            )),
            42 => opp.push(cmp_expr(
                div_expr(NumericField::EffTotalStreetVpipedBb, m_ratio_denom_expr()),
                CmpOp::Le,
                v,
            )),

            // All-in flags (for Call: opportunity-side too via CallIsAllIn; for Bet/Raise: action-side)
            34 => {
                if is_call {
                    opp.push(Pred::CallIsAllIn);
                }
                act_preds.push(Pred::IsModeAllIn);
            }
            35 => {
                if is_call {
                    opp.push(Pred::not(Pred::CallIsAllIn));
                }
                act_preds.push(Pred::not(Pred::IsModeAllIn));
            }

            // Legality & raise/call capability (opportunity-side)
            44 => opp.push(Pred::RaiseAvail),
            72 => opp.push(Pred::CallIsAllIn),
            73 => opp.push(Pred::not(Pred::CallIsAllIn)),
            74 => opp.push(Pred::NaiRaiseAvail),
            78 => opp.push(Pred::IsFirstRaiseOnStreet),
            81 => {
                opp.push(Pred::IsFirstRaiseOnStreet);
                opp.push(Pred::RaiseAvail);
            }

            // PossibleCall / PossibleRaise / PossibleBet ranges (opportunity-side)
            47 => opp.push(Pred::cmp_field(NumericField::ToCallBb, CmpOp::Ge, v)),
            48 => opp.push(Pred::cmp_field(NumericField::ToCallBb, CmpOp::Le, v)),
            49 => opp.push(Pred::cmp_field(NumericField::MinRaiseToBb, CmpOp::Ge, v)),
            50 => opp.push(Pred::cmp_field(NumericField::OwnStackBb, CmpOp::Ge, v)),
            51 => opp.push(Pred::cmp_field(NumericField::OwnStackBb, CmpOp::Ge, v)),
            52 => opp.push(cmp_expr(
                div_expr(NumericField::ToCallBb, m_ratio_denom_expr()),
                CmpOp::Ge,
                v,
            )),
            53 => opp.push(cmp_expr(
                div_expr(NumericField::ToCallBb, m_ratio_denom_expr()),
                CmpOp::Le,
                v,
            )),
            54 => opp.push(cmp_expr(
                div_expr(NumericField::MinRaiseToBb, m_ratio_denom_expr()),
                CmpOp::Ge,
                v,
            )),
            55 | 56 => opp.push(cmp_expr(
                div_expr(NumericField::OwnStackBb, m_ratio_denom_expr()),
                CmpOp::Ge,
                v,
            )),
            57 => opp.push(cmp_expr(
                div_expr(NumericField::ToCallBb, ArithExpr::Field(NumericField::PotBeforeBb)),
                CmpOp::Ge,
                v,
            )),
            58 => opp.push(cmp_expr(
                div_expr(NumericField::ToCallBb, ArithExpr::Field(NumericField::PotBeforeBb)),
                CmpOp::Le,
                v,
            )),
            59 => opp.push(cmp_expr(
                div_expr(
                    NumericField::MinRaiseAddBb,
                    ArithExpr::Field(NumericField::PotBeforeBb),
                ),
                CmpOp::Ge,
                v,
            )),
            60 | 61 => opp.push(cmp_expr(
                div_expr(
                    NumericField::OwnStackBb,
                    ArithExpr::Field(NumericField::PotBeforeBb),
                ),
                CmpOp::Ge,
                v,
            )),
            62 => opp.push(cmp_expr(
                div_expr(
                    NumericField::ToCallBb,
                    ArithExpr::Field(NumericField::StreetInitialPotBb),
                ),
                CmpOp::Ge,
                v,
            )),
            63 => opp.push(cmp_expr(
                div_expr(
                    NumericField::ToCallBb,
                    ArithExpr::Field(NumericField::StreetInitialPotBb),
                ),
                CmpOp::Le,
                v,
            )),
            64 => opp.push(cmp_expr(
                div_expr(
                    NumericField::MinRaiseAddBb,
                    ArithExpr::Field(NumericField::StreetInitialPotBb),
                ),
                CmpOp::Ge,
                v,
            )),
            65 | 66 => opp.push(cmp_expr(
                div_expr(
                    NumericField::OwnStackBb,
                    ArithExpr::Field(NumericField::StreetInitialPotBb),
                ),
                CmpOp::Ge,
                v,
            )),
            67 => opp.push(cmp_expr(
                div_expr(
                    NumericField::ToCallBb,
                    ArithExpr::Field(NumericField::FacingBetBb),
                ),
                CmpOp::Ge,
                v,
            )),
            68 => opp.push(cmp_expr(
                div_expr(
                    NumericField::ToCallBb,
                    ArithExpr::Field(NumericField::FacingBetBb),
                ),
                CmpOp::Le,
                v,
            )),
            69 => opp.push(cmp_expr(
                div_expr(
                    NumericField::MinRaiseToBb,
                    ArithExpr::Field(NumericField::FacingBetBb),
                ),
                CmpOp::Ge,
                v,
            )),
            70 | 71 => opp.push(cmp_expr(
                div_expr(
                    NumericField::OwnStackBb,
                    ArithExpr::Field(NumericField::FacingBetBb),
                ),
                CmpOp::Ge,
                v,
            )),
            82 => opp.push(cmp_expr(
                div_expr(
                    NumericField::ToCallBb,
                    ArithExpr::Field(NumericField::EffStackAtDecisionBb),
                ),
                CmpOp::Ge,
                v,
            )),
            83 => opp.push(cmp_expr(
                div_expr(
                    NumericField::ToCallBb,
                    ArithExpr::Field(NumericField::EffStackAtDecisionBb),
                ),
                CmpOp::Le,
                v,
            )),
            84 => opp.push(cmp_expr(
                div_expr(
                    NumericField::MinRaiseToBb,
                    ArithExpr::Field(NumericField::EffStackAtDecisionBb),
                ),
                CmpOp::Ge,
                v,
            )),
            85 => opp.push(cmp_expr(
                div_expr(
                    NumericField::OwnStackBb,
                    ArithExpr::Field(NumericField::EffStackAtDecisionBb),
                ),
                CmpOp::Ge,
                v,
            )),

            // Players left, straddle, limp
            86 => opp.push(Pred::cmp_field(NumericField::NLeft, CmpOp::Ge, v)),
            87 => opp.push(Pred::cmp_field(NumericField::NLeft, CmpOp::Le, v)),
            88 => opp.push(Pred::HeroPosIn(STRADDLE_POS_BIT)),
            89 => opp.push(Pred::not(Pred::HeroPosIn(STRADDLE_POS_BIT))),
            90 => {
                // IsLimp: preflop Call with no prior raise
                opp.push(Pred::NoRaiseBeforeOnStreet);
                opp.push(Pred::cmp_field(NumericField::ToCallBb, CmpOp::Gt, 0.0));
                act_preds.push(Pred::ActionIs(ActionMask::CALL));
            }
            91 => {
                // IsNotLimp: facing a raise when calling, or non-call action
                if act.action_type == H2nActionType::Call {
                    opp.push(Pred::not(Pred::NoRaiseBeforeOnStreet));
                }
            }
            92 => {
                // HadLimpOpp
                opp.push(Pred::NoRaiseBeforeOnStreet);
                opp.push(Pred::cmp_field(NumericField::ToCallBb, CmpOp::Gt, 0.0));
            }

            // Player-type / hero-nickname metadata params
            15 => opp.push(Pred::IsHeroByNickname),
            46 => opp.push(Pred::not(Pred::IsHeroByNickname)),
            36 | 37 | 38 | 43 | 45 => {
                let pname = p.name.as_deref().unwrap_or("meta");
                notes
                    .warnings
                    .push(format!("action_param:p{}({pname})", p.id));
            }
            other => {
                notes.warnings.push(format!("action_param:p{other}"));
            }
        }
    }

    if !act.stat_ranges.is_empty() {
        notes
            .warnings
            .push(format!("stat_ranges:{} filters", act.stat_ranges.len()));
    }

    (opp, act_preds)
}

#[inline]
fn street_has_actions(street: &StreetFilter) -> bool {
    street.branches.iter().any(|b| !b.actions.is_empty())
}

#[inline]
fn push_saw_street_pred(street: Street, preds: &mut Vec<Pred>) {
    match street {
        Street::Flop => preds.push(Pred::SawFlop),
        Street::Turn => preds.push(Pred::SawTurn),
        Street::River => preds.push(Pred::SawRiver),
        _ => {}
    }
}

fn make_hero_anchor_step(act: &ActionInFilter, street: Street) -> Option<LineStep> {
    let line_act = h2n_action_to_line_action(act.action_type)?;
    let mut step = LineStep::simple(LineActor::Hero, line_act);
    step.street = Some(street);
    if act.params.iter().any(|p| p.id == 0) {
        step.first_on_street = true;
    }
    Some(step)
}

/// If EVERY non-empty branch of a prior street constrains Hero's position, hoists the union
/// of those Hero position masks so non-matching hands short-circuit immediately.
fn hoist_prior_hero_pos(prior_streets: &[&StreetFilter], opp_parts: &mut Vec<Pred>) {
    for ps in prior_streets {
        if !street_has_actions(ps) {
            continue;
        }
        let mut all_branches_bound_hero = true;
        let mut union_mask = 0u16;
        for br in &ps.branches {
            if br.actions.is_empty() {
                continue;
            }
            let mut br_mask: Option<u16> = None;
            for a in &br.actions {
                if a.is_players_action {
                    if let Some(pmask) = a.positions_mask {
                        let pd_m = h2n_pos_mask_to_pd_mask(pmask);
                        br_mask = Some(match br_mask {
                            Some(prev) => prev & pd_m,
                            None => pd_m,
                        });
                    }
                }
            }
            if let Some(m) = br_mask {
                union_mask |= m;
            } else {
                all_branches_bound_hero = false;
                break;
            }
        }
        if all_branches_bound_hero {
            if union_mask != 0 {
                opp_parts.push(Pred::HeroPosIn(union_mask));
            } else {
                opp_parts.push(Pred::False);
            }
        }
    }
}

/// Builds bounded (<= 64) chronological combinations of prior-street steps and extra predicates,
/// sharing `slot_map` so `PlayerId` (`OppVar`) binds consistently across streets.
fn build_prior_combos(
    prior_streets: &[&StreetFilter],
    slot_map: &mut HashMap<i32, u8>,
    notes: &mut FilterCompileNotes,
) -> Vec<(Vec<LineStep>, Vec<Pred>)> {
    let mut prior_combos: Vec<(Vec<LineStep>, Vec<Pred>)> = vec![(Vec::new(), Vec::new())];
    // Total combinations before the 64-branch cap (product of non-empty branches per street).
    let mut total = 1usize;
    for ps in prior_streets {
        let Some(st) = h2n_street_to_pd(ps.street) else {
            continue;
        };
        if !street_has_actions(ps) {
            continue;
        }
        let mut next_combos = Vec::new();
        for (existing_steps, existing_preds) in &prior_combos {
            for br in &ps.branches {
                if br.actions.is_empty() {
                    continue;
                }
                let mut steps = existing_steps.clone();
                let mut preds = existing_preds.clone();
                for a in &br.actions {
                    if let Some(ls) =
                        compile_history_step(a, st, true, slot_map, Some(&mut preds), notes)
                    {
                        steps.push(ls);
                    }
                }
                next_combos.push((steps, preds));
                // Bound combinatorial explosion on extreme multi-branch filters
                if next_combos.len() >= 64 {
                    break;
                }
            }
            if next_combos.len() >= 64 {
                break;
            }
        }
        if !next_combos.is_empty() {
            let usable = ps.branches.iter().filter(|br| !br.actions.is_empty()).count();
            total = total.saturating_mul(usable);
            prior_combos = next_combos;
        }
    }
    let dropped = total.saturating_sub(prior_combos.len());
    if dropped > 0 {
        notes
            .warnings
            .push(format!("prior_combos_capped:max=64,dropped={dropped}"));
    }
    prior_combos
}

/// Compiles prior streets as independent per-street OR-of-branches `LinePattern`s.
fn compile_independent_prior_streets(
    prior_streets: &[&StreetFilter],
    opp_parts: &mut Vec<Pred>,
    notes: &mut FilterCompileNotes,
) {
    for ps in prior_streets {
        let Some(st) = h2n_street_to_pd(ps.street) else {
            continue;
        };
        let mut br_preds = Vec::new();
        for br in &ps.branches {
            if br.actions.is_empty() {
                continue;
            }
            let mut local_slots = HashMap::new();
            let mut br_extra = Vec::new();
            let steps: Vec<LineStep> = br
                .actions
                .iter()
                .filter_map(|a| {
                    compile_history_step(a, st, true, &mut local_slots, Some(&mut br_extra), notes)
                })
                .collect();
            if !steps.is_empty() {
                br_extra.push(Pred::LineMatch(LinePattern {
                    street: Some(st),
                    cross_street: false,
                    anchor: LineAnchor::Contiguous,
                    steps,
                }));
                br_preds.push(simplify_and(br_extra));
            } else if !br_extra.is_empty() {
                br_preds.push(simplify_and(br_extra));
            }
        }
        if !br_preds.is_empty() {
            opp_parts.push(simplify_or(br_preds));
        }
    }
}

/// Compiles `StreetDetails` (`InitialPlayersCountRange` & `InitialPotRange`) into predicates.
fn compile_street_details(
    details: &StreetDetails,
    street: Street,
    use_decision_fields: bool,
) -> Vec<Pred> {
    let mut preds = Vec::new();
    if let Some(p_range) = &details.initial_players_count {
        let field = if use_decision_fields {
            NumericField::NStreet
        } else {
            match street {
                Street::Flop => NumericField::NFlop,
                Street::Turn => NumericField::NTurn,
                Street::River => NumericField::NRiver,
                _ => NumericField::NPlayers,
            }
        };
        if let Some(lo) = p_range.left.filter(|&v| v > 0.0) {
            preds.push(Pred::cmp_field(field, CmpOp::Ge, lo));
        }
        if let Some(hi) = p_range.right {
            preds.push(Pred::cmp_field(field, CmpOp::Le, hi));
        }
    }
    if let Some(pot_range) = &details.initial_pot {
        let pot_field = if use_decision_fields {
            Some(NumericField::StreetInitialPotBb)
        } else {
            match street {
                Street::Flop => Some(NumericField::FlopInitialPotBb),
                Street::Turn => Some(NumericField::TurnInitialPotBb),
                Street::River => Some(NumericField::RiverInitialPotBb),
                _ => None,
            }
        };
        if let Some(pf) = pot_field {
            if let Some(lo) = pot_range.left.filter(|&v| v > 0.0) {
                preds.push(Pred::cmp_field(pf, CmpOp::Ge, lo));
            }
            if let Some(hi) = pot_range.right {
                preds.push(Pred::cmp_field(pf, CmpOp::Le, hi));
            }
        }
    }
    preds
}

/// Compiles a complete single-street OR cross-street branch combination into `(opp, act)` predicates.
fn compile_single_street_branch(
    prior_streets: &[&StreetFilter],
    target_street_block: &StreetFilter,
    target_branch: &ActionRow,
    target_street: Street,
    notes: &mut FilterCompileNotes,
) -> (Pred, Pred) {
    let mut opp_parts = Vec::new();
    let mut act_parts = Vec::new();

    // Locate the scoring Hero action (last HERO action in `target_branch`).
    let last_hero_idx = target_branch
        .actions
        .iter()
        .rposition(|a| a.is_players_action);

    // Target street details (`InitialPlayersCountRange`, `InitialPotRange`)
    if let Some(det) = &target_street_block.details {
        opp_parts.extend(compile_street_details(det, target_street, last_hero_idx.is_some()));
    }

    // Prior street details
    for ps in prior_streets {
        if let (Some(st), Some(det)) = (h2n_street_to_pd(ps.street), &ps.details) {
            opp_parts.extend(compile_street_details(det, st, false));
        }
    }

    let has_cross_street_slots = prior_streets.iter().any(|ps| {
        ps.branches
            .iter()
            .flat_map(|b| b.actions.iter())
            .any(|a| a.player_id.is_some_and(|id| id > 0))
    });

    if let Some(hero_idx) = last_hero_idx {
        let scoring_action = &target_branch.actions[hero_idx];
        let (h_opp, h_act) = compile_scoring_hero_action(scoring_action, target_street, notes);
        opp_parts.extend(h_opp);
        act_parts.extend(h_act);

        let prefix_actions = &target_branch.actions[..hero_idx];
        let suffix_actions = &target_branch.actions[hero_idx + 1..];
        // Fast-path hoist: Hero's seat position never changes across a hand, so any `positions_mask`
        // on an earlier Hero action in `prefix_actions` (e.g., Fv3Bet EP, 4Bet EP, FvIso EP) is also
        // a hand-level `HeroPosIn` opportunity constraint.
        for pa in prefix_actions {
            if pa.is_players_action {
                if let Some(pmask) = pa.positions_mask {
                    let pd_mask = h2n_pos_mask_to_pd_mask(pmask);
                    if pd_mask != 0 {
                        opp_parts.push(Pred::HeroPosIn(pd_mask));
                    } else if (pmask & 0x7FF) != 0 {
                        opp_parts.push(Pred::False);
                    }
                }
            }
        }
        hoist_prior_hero_pos(prior_streets, &mut opp_parts);

        let mut slot_map: HashMap<i32, u8> = HashMap::new();

        if has_cross_street_slots && !prior_streets.is_empty() {
            // Build cross-street LinePattern combining prior streets + target prefix so `PlayerId` (`OppVar`) binds across streets!
            let prior_combos = build_prior_combos(prior_streets, &mut slot_map, notes);
            let target_prefix_steps: Vec<LineStep> = prefix_actions
                .iter()
                .filter_map(|a| {
                    compile_history_step(a, target_street, false, &mut slot_map, Some(&mut opp_parts), notes)
                })
                .collect();

            let cross_anchor = if target_prefix_steps.is_empty() {
                LineAnchor::Contiguous
            } else {
                LineAnchor::CrossStreetContiguousSuffix
            };
            let mut combo_preds = Vec::new();
            for (mut steps, mut extra_preds) in prior_combos {
                steps.extend(target_prefix_steps.iter().cloned());
                if !steps.is_empty() {
                    extra_preds.push(Pred::LineMatch(LinePattern {
                        street: None,
                        cross_street: true,
                        anchor: cross_anchor,
                        steps,
                    }));
                    combo_preds.push(simplify_and(extra_preds));
                } else if !extra_preds.is_empty() {
                    combo_preds.push(simplify_and(extra_preds));
                }
            }
            if !combo_preds.is_empty() {
                opp_parts.push(simplify_or(combo_preds));
            }
            // Also enforce exact/suffix anchoring on target street so extra trailing raises never falsely match!
            if !target_prefix_steps.is_empty() {
                let mut local_slots = HashMap::new();
                let mut local_notes = FilterCompileNotes::default();
                let local_steps: Vec<LineStep> = prefix_actions
                    .iter()
                    .filter_map(|a| {
                        compile_history_step(a, target_street, false, &mut local_slots, None, &mut local_notes)
                    })
                    .collect();
                if !local_steps.is_empty() {
                    let first_is_p0 = prefix_actions
                        .first()
                        .is_some_and(|a| a.params.iter().any(|p| p.id == 0));
                    let anchor = if first_is_p0 {
                        LineAnchor::Exact
                    } else {
                        LineAnchor::Suffix
                    };
                    opp_parts.push(Pred::LineMatch(LinePattern {
                        street: Some(target_street),
                        cross_street: false,
                        anchor,
                        steps: local_steps,
                    }));
                }
            }
        } else {
            // Prior streets as independent per-street OR-of-branches LinePatterns (fast & exact!)
            compile_independent_prior_streets(prior_streets, &mut opp_parts, notes);

            // Preceding actions on target street before Hero's scoring decision
            let target_prefix_steps: Vec<LineStep> = prefix_actions
                .iter()
                .filter_map(|a| {
                    compile_history_step(a, target_street, false, &mut slot_map, Some(&mut opp_parts), notes)
                })
                .collect();
            if !target_prefix_steps.is_empty() {
                let first_is_p0 = prefix_actions
                    .first()
                    .is_some_and(|a| a.params.iter().any(|p| p.id == 0));
                let anchor = if first_is_p0 {
                    LineAnchor::Exact
                } else {
                    LineAnchor::Suffix
                };
                opp_parts.push(Pred::LineMatch(LinePattern {
                    street: Some(target_street),
                    cross_street: false,
                    anchor,
                    steps: target_prefix_steps,
                }));
            }
        }

        // Actions AFTER Hero's last scoring decision on `target_street` (e.g. cold-call followups, RvBB vs RvCC)
        if !suffix_actions.is_empty() {
            if let Some(hero_step) = make_hero_anchor_step(scoring_action, target_street) {
                let suffix_shares_prior_slot = !prior_streets.is_empty()
                    && suffix_actions.iter().any(|sa| {
                        sa.player_id.is_some_and(|pid| {
                            pid > 0
                                && prior_streets.iter().any(|ps| {
                                    ps.branches.iter().any(|b| {
                                        b.actions.iter().any(|a| a.player_id == Some(pid))
                                    })
                                })
                        })
                    });

                if suffix_shares_prior_slot {
                    let mut act_slots = HashMap::new();
                    let mut discard_notes = FilterCompileNotes::default();
                    let act_combos =
                        build_prior_combos(prior_streets, &mut act_slots, &mut discard_notes);
                    let cross_prefix_steps: Vec<LineStep> = prefix_actions
                        .iter()
                        .filter_map(|a| {
                            compile_history_step(
                                a,
                                target_street,
                                false,
                                &mut act_slots,
                                None,
                                &mut discard_notes,
                            )
                        })
                        .collect();
                    let cross_suffix_steps: Vec<LineStep> = suffix_actions
                        .iter()
                        .filter_map(|a| {
                            compile_history_step(a, target_street, true, &mut act_slots, None, notes)
                        })
                        .collect();
                    if !cross_suffix_steps.is_empty() {
                        let mut combo_preds = Vec::with_capacity(act_combos.len());
                        for (mut steps, mut extra_preds) in act_combos {
                            let hero_step_idx = steps.len() + cross_prefix_steps.len();
                            steps.extend(cross_prefix_steps.iter().cloned());
                            steps.push(hero_step.clone());
                            steps.extend(cross_suffix_steps.iter().cloned());
                            if hero_step_idx <= u8::MAX as usize {
                                extra_preds.push(Pred::LineMatch(LinePattern {
                                    street: None,
                                    cross_street: true,
                                    anchor: LineAnchor::DecisionFullLine {
                                        hero_step_idx: hero_step_idx as u8,
                                    },
                                    steps,
                                }));
                                combo_preds.push(simplify_and(extra_preds));
                            }
                        }
                        if !combo_preds.is_empty() {
                            act_parts.push(simplify_or(combo_preds));
                        }
                    }
                } else {
                    let mut full_slots = HashMap::new();
                    let mut discard_notes = FilterCompileNotes::default();
                    let mut steps: Vec<LineStep> = prefix_actions
                        .iter()
                        .filter_map(|a| {
                            compile_history_step(
                                a,
                                target_street,
                                false,
                                &mut full_slots,
                                None,
                                &mut discard_notes,
                            )
                        })
                        .collect();
                    let hero_step_idx = steps.len();
                    steps.push(hero_step);
                    let mut suffix_steps: Vec<LineStep> = suffix_actions
                        .iter()
                        .filter_map(|a| {
                            compile_history_step(
                                a,
                                target_street,
                                true,
                                &mut full_slots,
                                None,
                                notes,
                            )
                        })
                        .collect();
                    if !suffix_steps.is_empty() && hero_step_idx <= u8::MAX as usize {
                        steps.append(&mut suffix_steps);
                        act_parts.push(Pred::LineMatch(LinePattern {
                            street: Some(target_street),
                            cross_street: false,
                            anchor: LineAnchor::DecisionFullLine {
                                hero_step_idx: hero_step_idx as u8,
                            },
                            steps,
                        }));
                    }
                }
            }
        }

        // Preflop opener sizing (`p5/p6`) and multi-position mask (`OpenerPosIn`) when present in prefix
        // (handles e.g. Squeeze vs 2.0-2.4bb HJ-BU open even with a cold-caller between opener and Hero!)
        if target_street == Street::Preflop {
            if let Some(opener) = prefix_actions.iter().find(|a| {
                a.action_type == H2nActionType::Raise
                    && a.params.iter().any(|p| p.id == 0 || p.id == 78)
            }) {
                if !opener.is_players_action {
                    if let Some(pmask) = opener.positions_mask {
                        let pd_mask = h2n_pos_mask_to_pd_mask(pmask);
                        if pd_mask != 0 && pd_mask.count_ones() > 1 && (pd_mask & STRADDLE_POS_BIT) == 0 {
                            opp_parts.push(Pred::OpenerPosIn(pd_mask));
                        }
                    }
                }
                for p in &opener.params {
                    if !p.value.is_finite() {
                        continue;
                    }
                    match p.id {
                        5 => opp_parts.push(Pred::cmp_field(
                            NumericField::OpenToBb,
                            CmpOp::Ge,
                            p.value,
                        )),
                        6 => opp_parts.push(Pred::cmp_field(
                            NumericField::OpenToBb,
                            CmpOp::Le,
                            p.value,
                        )),
                        _ => {}
                    }
                }
            }
        }

        // Apply opponent position mask, sizing bounds (`p5..p10`, `p13/p14`), and all-in flags (`p34/p35`)
        // from the immediately preceding non-fold opponent action before Hero's decision.
        // NOTE: Never emit `Pred::OppPosIn` here — `OppPosIn` checks `dec.hu_opp_pos` (which is 0 on
        // every non-HU street such as 6-max/9-max preflop and multiway pots). Every opponent step's
        // exact position mask (single-bit or multi-bit) is already enforced in `LineStep::position_mask`.
        if let Some(prev_opp) = prefix_actions
            .iter()
            .rev()
            .find(|a| a.action_type != H2nActionType::Fold)
            .filter(|a| !a.is_players_action)
        {
            if matches!(prev_opp.action_type, H2nActionType::Bet | H2nActionType::Raise) {
                if let Some(pmask) = prev_opp.positions_mask {
                    let pd_mask = h2n_pos_mask_to_pd_mask(pmask);
                    if pd_mask != 0 && pd_mask.count_ones() > 1 && (pd_mask & STRADDLE_POS_BIT) == 0 {
                        opp_parts.push(Pred::AggrPosIn(pd_mask));
                    }
                }
                for p in &prev_opp.params {
                    let v = p.value;
                    if !v.is_finite() {
                        continue;
                    }
                    match p.id {
                        5 => opp_parts.push(Pred::cmp_field(
                            NumericField::FacingEffectiveBetBb,
                            CmpOp::Ge,
                            v,
                        )),
                        6 => opp_parts.push(Pred::cmp_field(
                            NumericField::FacingEffectiveBetBb,
                            CmpOp::Le,
                            v,
                        )),
                        7 => {
                            opp_parts.push(Pred::cmp_field(
                                NumericField::FacingSizeToPotBp,
                                CmpOp::Ge,
                                v * 10_000.0,
                            ));
                        }
                        8 => {
                            opp_parts.push(Pred::cmp_field(
                                NumericField::FacingSizeToPotBp,
                                CmpOp::Le,
                                v * 10_000.0,
                            ));
                        }
                        9 => opp_parts.push(Pred::cmp_field(
                            NumericField::FacingSizeToInitialPotBp,
                            CmpOp::Ge,
                            v * 10_000.0,
                        )),
                        10 => opp_parts.push(Pred::cmp_field(
                            NumericField::FacingSizeToInitialPotBp,
                            CmpOp::Le,
                            v * 10_000.0,
                        )),
                        13 if prev_opp.action_type == H2nActionType::Raise => {
                            opp_parts.push(Pred::cmp_field(
                                NumericField::FacingSizeToPrevActionBp,
                                CmpOp::Ge,
                                v * 10_000.0,
                            ));
                        }
                        14 if prev_opp.action_type == H2nActionType::Raise => {
                            opp_parts.push(Pred::cmp_field(
                                NumericField::FacingSizeToPrevActionBp,
                                CmpOp::Le,
                                v * 10_000.0,
                            ));
                        }
                        34 => opp_parts.push(Pred::FacingAllIn),
                        35 => opp_parts.push(Pred::not(Pred::FacingAllIn)),
                        _ => {}
                    }
                }
            }
        }
    } else {
        // Branch contains NO Hero action (e.g., pure board/opponent event filter on this street)
        push_saw_street_pred(target_street, &mut opp_parts);
        hoist_prior_hero_pos(prior_streets, &mut opp_parts);

        let target_shares_prior_slot = !prior_streets.is_empty()
            && target_branch.actions.iter().any(|a| {
                a.player_id.is_some_and(|pid| {
                    pid > 0
                        && prior_streets.iter().any(|ps| {
                            ps.branches
                                .iter()
                                .any(|b| b.actions.iter().any(|pa| pa.player_id == Some(pid)))
                        })
                })
            });

        if !prior_streets.is_empty() {
            if has_cross_street_slots {
                let mut opp_slots = HashMap::new();
                let mut opp_combos = build_prior_combos(prior_streets, &mut opp_slots, notes);
                let mut combo_preds = Vec::with_capacity(opp_combos.len());
                for (steps, mut extra_preds) in opp_combos.drain(..) {
                    if !steps.is_empty() {
                        extra_preds.push(Pred::LineMatch(LinePattern {
                            street: None,
                            cross_street: true,
                            anchor: LineAnchor::Contiguous,
                            steps,
                        }));
                        combo_preds.push(simplify_and(extra_preds));
                    } else if !extra_preds.is_empty() {
                        combo_preds.push(simplify_and(extra_preds));
                    }
                }
                if !combo_preds.is_empty() {
                    opp_parts.push(simplify_or(combo_preds));
                }
            } else {
                compile_independent_prior_streets(prior_streets, &mut opp_parts, notes);
            }
        }

        if target_shares_prior_slot {
            let mut act_slots = HashMap::new();
            let mut discard_notes = FilterCompileNotes::default();
            let act_combos =
                build_prior_combos(prior_streets, &mut act_slots, &mut discard_notes);
            let target_steps: Vec<LineStep> = target_branch
                .actions
                .iter()
                .filter_map(|a| {
                    compile_history_step(a, target_street, true, &mut act_slots, None, notes)
                })
                .collect();
            if !target_steps.is_empty() {
                let mut combo_preds = Vec::with_capacity(act_combos.len());
                for (mut steps, mut extra_preds) in act_combos {
                    steps.extend(target_steps.iter().cloned());
                    extra_preds.push(Pred::LineMatch(LinePattern {
                        street: None,
                        cross_street: true,
                        anchor: LineAnchor::Contiguous,
                        steps,
                    }));
                    combo_preds.push(simplify_and(extra_preds));
                }
                act_parts.push(simplify_or(combo_preds));
            } else {
                act_parts.push(Pred::True);
            }
        } else {
            let mut slot_map = HashMap::new();
            let steps: Vec<LineStep> = target_branch
                .actions
                .iter()
                .filter_map(|a| {
                    compile_history_step(a, target_street, true, &mut slot_map, None, notes)
                })
                .collect();
            if !steps.is_empty() {
                act_parts.push(Pred::LineMatch(LinePattern {
                    street: Some(target_street),
                    cross_street: false,
                    anchor: LineAnchor::Contiguous,
                    steps,
                }));
            } else {
                act_parts.push(Pred::True);
            }
        }
    }

    (simplify_and(opp_parts), simplify_and(act_parts))
}

/// Detects the canonical H2N3 "All folded to BB" walk idiom:
/// `Hero = BB` (strictly BB in `hand_options` `p17`) + single preflop branch with a single
/// opponent `Fold` from `SB` (`p0: IsFirstNonFoldActionOnStreet`, optional `p3`/`p4`, no
/// sizing/stack/straddle/slot/stat_range constraints) and no prior or trailing streets.
/// Compiling its action predicate to `Pred::Walk` (`pf_flags::BB_WALK`):
/// - matches dead-SB walks (where PokerDesk keeps `BTN` as `BTN` and no seat has `Position::Sb`),
/// - rejects straddle pots where HJ..SB fold and BB still faces the straddle,
/// - rejects cash live extra-blind posters / incomplete HHs where >=2 seats remain non-folded,
/// - avoids enabling fold-token emission (`opts.line_mask |= 1<<6`) for the entire EVA popup.
fn is_h2n_bb_walk_filter(
    filter: &FilterEntity,
    prior_blocks: &[&StreetFilter],
    trailing_detail_blocks: &[&StreetFilter],
    target_block: &StreetFilter,
    target_street: Street,
) -> bool {
    if target_street != Street::Preflop
        || !prior_blocks.is_empty()
        || !trailing_detail_blocks.is_empty()
    {
        return false;
    }
    let mut hero_pos_mask: Option<u16> = None;
    for opt in &filter.hand_options {
        if opt.id == 17 && opt.value.is_finite() && opt.value >= 0.0 {
            let pd_mask = h2n_pos_mask_to_pd_mask(opt.value as u32);
            hero_pos_mask = Some(match hero_pos_mask {
                Some(prev) => prev & pd_mask,
                None => pd_mask,
            });
        }
    }
    if hero_pos_mask != Some(pos_bit(Position::Bb)) {
        return false;
    }
    let mut non_empty = target_block.branches.iter().filter(|b| !b.actions.is_empty());
    let Some(br) = non_empty.next() else {
        return false;
    };
    if non_empty.next().is_some() || br.actions.len() != 1 {
        return false;
    }
    let a = &br.actions[0];
    if a.is_players_action
        || a.action_type != H2nActionType::Fold
        || a.player_id.is_some_and(|id| id > 0)
        || !a.stat_ranges.is_empty()
    {
        return false;
    }
    if a.positions_mask.map(h2n_pos_mask_to_pd_mask) != Some(pos_bit(Position::Sb)) {
        return false;
    }
    let has_p0 = a.params.iter().any(|p| p.id == 0 && p.value.is_finite());
    let only_walk_params = a
        .params
        .iter()
        .all(|p| matches!(p.id, 0 | 3 | 4) && p.value.is_finite());
    has_p0 && only_walk_params
}

/// Compiles a decoded H2N3 `FilterEntity` into an executable `pd_stats::PlainStatDef`.
pub fn compile_h2n_filter(filter: &FilterEntity) -> CompiledH2nFilter {
    let stat_id = h2n_filter_stat_id(filter.header.id);
    let mut notes = FilterCompileNotes::default();
    for w in &filter.decode_warnings {
        if !notes.warnings.contains(w) {
            notes.warnings.push(w.clone());
        }
    }

    // 1. Hand-level constraints (`HandOptions`, `PreflopRange`, `BoardTree`)
    // In H2N3, public board texture predicates (`board_flop/turn/river`) constrain Opportunity,
    // while private Hero card conditions (`preflop_range` or `hand_flop/turn/river`) flip the stat
    // into a hand-strength share over known-card actions (`ContainsHandStrengthConditions`):
    //   opp = public_opp AND target_action AND HasHoleCards
    //   act = hand_strength_preds
    let (mut hand_preds, per_stat_qf) = compile_hand_options(&filter.hand_options, &mut notes);
    let mut hand_strength_preds: Vec<Pred> = Vec::new();
    if let Some(hs) = &filter.hand_strength {
        if !hs.is_full_preflop_range {
            if let Some(p) = compile_preflop_range_169(&hs.preflop_range) {
                hand_strength_preds.push(p);
            }
        }
        if let Some(bt) = &hs.board_tree {
            let (board_only, hand_only) = split_board_tree(bt);
            hand_preds.extend(board_only);
            hand_strength_preds.extend(hand_only);
        }
    }
    let has_hero_card_filter = !hand_strength_preds.is_empty();

    // Collect non-empty street blocks (or street blocks with details).
    let active_streets: Vec<&StreetFilter> = filter
        .streets
        .iter()
        .filter(|s| {
            s.branches.iter().any(|b| !b.actions.is_empty())
                || s.details.as_ref().is_some_and(|d| {
                    d.initial_players_count
                        .as_ref()
                        .is_some_and(|r| !r.is_unbounded())
                        || d.initial_pot.as_ref().is_some_and(|r| !r.is_unbounded())
                })
        })
        .collect();

    // Case A: Pure hand-level filter (no action streets -> e.g. Hands / All Hands / BB range)
    if active_streets.is_empty() {
        let (opp, act) = if has_hero_card_filter {
            hand_preds.push(Pred::HasHoleCards);
            (simplify_and(hand_preds), simplify_and(hand_strength_preds))
        } else {
            (simplify_and(hand_preds), Pred::True)
        };
        let mut def = PlainStatDef::freq(
            stat_id.clone(),
            StatScope::Hand,
            opp,
            act,
            filter.header.name.clone(),
        )
        .with_label(filter.header.name.clone())
        .with_group("h2n3");
        if let Some(qf) = per_stat_qf {
            def = def.with_filter(qf);
        }
        return CompiledH2nFilter {
            filter_id: filter.header.id,
            stat_id,
            def,
            notes,
        };
    }

    // Case B: `IsStreetsOR == true` (match ANY street block as an alternative!)
    if filter.is_streets_or && active_streets.len() > 1 {
        let mut branch_pairs: Vec<(Pred, Pred)> = Vec::new();
        let mut has_preflop = false;
        let mut has_postflop = false;

        for sb in &active_streets {
            let Some(st) = h2n_street_to_pd(sb.street) else {
                continue;
            };
            if st == Street::Preflop {
                has_preflop = true;
            } else {
                has_postflop = true;
            }
            if !street_has_actions(sb) {
                let mut o = vec![Pred::StreetIs(st)];
                if let Some(det) = &sb.details {
                    o.extend(compile_street_details(det, st, true));
                }
                branch_pairs.push((simplify_and(o), Pred::True));
            } else {
                for br in &sb.branches {
                    if br.actions.is_empty() {
                        continue;
                    }
                    let (b_opp, b_act) = compile_single_street_branch(&[], sb, br, st, &mut notes);
                    branch_pairs.push((simplify_and(vec![Pred::StreetIs(st), b_opp]), b_act));
                }
            }
        }

        let scope = if has_preflop && has_postflop {
            StatScope::AnyDecision
        } else if has_postflop {
            StatScope::Postflop
        } else {
            StatScope::Preflop
        };

        let opp_union = simplify_or(branch_pairs.iter().map(|(o, _)| o.clone()).collect());
        let act_union = simplify_or(
            branch_pairs
                .into_iter()
                .map(|(o, a)| simplify_and(vec![o, a]))
                .collect(),
        );
        let (final_opp, final_act) = if has_hero_card_filter {
            hand_preds.push(Pred::HasHoleCards);
            hand_preds.push(act_union);
            (simplify_and(hand_preds), simplify_and(hand_strength_preds))
        } else {
            hand_preds.push(opp_union);
            (simplify_and(hand_preds), act_union)
        };
        let mut def = PlainStatDef::freq(
            stat_id.clone(),
            scope,
            final_opp,
            final_act,
            filter.header.name.clone(),
        )
        .with_label(filter.header.name.clone())
        .with_group("h2n3");
        if let Some(qf) = per_stat_qf {
            def = def.with_filter(qf);
        }
        return CompiledH2nFilter {
            filter_id: filter.header.id,
            stat_id,
            def,
            notes,
        };
    }

    // Case C: Chronological streets (prior streets AND target street OR-branches + optional trailing detail-only streets).
    let Some(last_action_idx) = active_streets.iter().rposition(|s| street_has_actions(s)) else {
        // Pure details-only streets (no actions on any street, e.g. PRE NPlayers>=3 + FLOP NFlop==2)
        for sb in &active_streets {
            let Some(st) = h2n_street_to_pd(sb.street) else {
                continue;
            };
            push_saw_street_pred(st, &mut hand_preds);
            if let Some(det) = &sb.details {
                hand_preds.extend(compile_street_details(det, st, false));
            }
        }
        let (final_opp, final_act) = if has_hero_card_filter {
            hand_preds.push(Pred::HasHoleCards);
            (simplify_and(hand_preds), simplify_and(hand_strength_preds))
        } else {
            (simplify_and(hand_preds), Pred::True)
        };
        let mut def = PlainStatDef::freq(
            stat_id.clone(),
            StatScope::Hand,
            final_opp,
            final_act,
            filter.header.name.clone(),
        )
        .with_label(filter.header.name.clone())
        .with_group("h2n3");
        if let Some(qf) = per_stat_qf {
            def = def.with_filter(qf);
        }
        return CompiledH2nFilter {
            filter_id: filter.header.id,
            stat_id,
            def,
            notes,
        };
    };

    let target_block = active_streets[last_action_idx];
    let prior_blocks = &active_streets[..last_action_idx];
    let trailing_detail_blocks = &active_streets[last_action_idx + 1..];
    let target_street = h2n_street_to_pd(target_block.street).unwrap_or(Street::Preflop);

    let mut trailing_preds = Vec::new();
    for tb in trailing_detail_blocks {
        let Some(st) = h2n_street_to_pd(tb.street) else {
            continue;
        };
        push_saw_street_pred(st, &mut trailing_preds);
        if let Some(det) = &tb.details {
            trailing_preds.extend(compile_street_details(det, st, false));
        }
    }

    // Check if ANY non-empty branch on the target street has a Hero action; if none do, use Hand scope.
    let target_has_hero_action = target_block
        .branches
        .iter()
        .filter(|b| !b.actions.is_empty())
        .any(|b| b.actions.iter().any(|a| a.is_players_action));

    let scope = if target_has_hero_action {
        street_to_scope(target_street)
    } else {
        StatScope::Hand
    };

    let mut branch_pairs: Vec<(Pred, Pred)> = Vec::with_capacity(target_block.branches.len());
    for br in &target_block.branches {
        if br.actions.is_empty() {
            continue;
        }
        branch_pairs.push(compile_single_street_branch(
            prior_blocks,
            target_block,
            br,
            target_street,
            &mut notes,
        ));
    }

    let (combined_opp, mut combined_act) = if branch_pairs.len() == 1 {
        branch_pairs.pop().unwrap()
    } else {
        let opp_or = simplify_or(branch_pairs.iter().map(|(o, _)| o.clone()).collect());
        let first_act = &branch_pairs[0].1;
        // Mathematical identity: (o1 ∧ a) ∨ (o2 ∧ a) ≡ (o1 ∨ o2) ∧ a.
        // Keeping pure `a` unlocks VM `quick_act_mask` (1-cycle bitmask check) and avoids re-running LineMatch!
        let act_or = if branch_pairs.iter().all(|(_, a)| a == first_act) {
            first_act.clone()
        } else {
            simplify_or(
                branch_pairs
                    .into_iter()
                    .map(|(o, a)| simplify_and(vec![o, a]))
                    .collect(),
            )
        };
        (opp_or, act_or)
    };
    if is_h2n_bb_walk_filter(
        filter,
        prior_blocks,
        trailing_detail_blocks,
        target_block,
        target_street,
    ) {
        combined_act = Pred::Walk;
    }
    if !trailing_preds.is_empty() {
        let mut full_act = vec![combined_act];
        full_act.extend(trailing_preds);
        combined_act = simplify_and(full_act);
    }

    let (final_opp, final_act) = if has_hero_card_filter {
        hand_preds.push(Pred::HasHoleCards);
        hand_preds.push(combined_opp);
        hand_preds.push(combined_act);
        (simplify_and(hand_preds), simplify_and(hand_strength_preds))
    } else {
        hand_preds.push(combined_opp);
        (simplify_and(hand_preds), combined_act)
    };
    let mut def = PlainStatDef::freq(
        stat_id.clone(),
        scope,
        final_opp,
        final_act,
        filter.header.name.clone(),
    )
    .with_label(filter.header.name.clone())
    .with_group("h2n3");

    if let Some(qf) = per_stat_qf {
        def = def.with_filter(qf);
    }

    CompiledH2nFilter {
        filter_id: filter.header.id,
        stat_id,
        def,
        notes,
    }
}

// ============================================================================
// H2N3 ExpressionStat Formula Rewriter -> `pd_stats::ExpressionStatDef`
// ============================================================================

/// Rewrites a raw H2N3 `.exst`/`.exstl` formula string into canonical `pd_stats` syntax:
/// - `Value(-485002623)` -> `Value(h2n_f_-485002623)`
/// - `Cases(123)` -> `Cases(h2n_f_123)`
/// - `Opps(123)` -> `Opps(h2n_f_123)`
/// - `WonHandCases(123)` -> `WonHandCases(h2n_f_123)`
/// - `WentToSDCases(123)` -> `WentToSDCases(h2n_f_123)`
/// - `WonHandAtSDCases(123)` -> `WonHandAtSDCases(h2n_f_123)`
/// - `AmountWon(123)` -> `AmountWon(h2n_f_123)`
/// - `ActionProfit(123)` -> `EVFromNodeBB(h2n_f_123)`
/// Preserves all arithmetic, nested `if(cond, a, b)`, `and`, `or`, `not`, comparisons, and floats.
pub fn translate_h2n_expression_formula(raw: &str) -> String {
    let empty = BTreeSet::new();
    translate_h2n_expression_formula_with_catalog(raw, &empty, &empty)
}

/// Extracts all numeric H2N3 stat IDs referenced by `Value(<id>)`, `Cases(<id>)`, `Opps(<id>)`,
/// `WonHandCases(<id>)`, `WentToSDCases(<id>)`, `WonHandAtSDCases(<id>)`, `LostHandAtSDCases(<id>)`,
/// `AmountWon(<id>)`, `AmountWonCurrency(<id>)`, and `ActionProfit(<id>)` inside an `.exst` formula.
pub fn extract_h2n_formula_stat_ids(raw: &str) -> Vec<i32> {
    let empty = BTreeSet::new();
    let mut ids = Vec::new();
    let _ = scan_h2n_expression_formula(raw, &empty, &empty, Some(&mut ids));
    ids
}

/// Catalog-aware H2N3 formula rewriter resolving expression-to-expression IDs to `h2n_e_<id>`
/// when an integer argument is absent from `filter_ids` and present in `expr_ids`.
pub fn translate_h2n_expression_formula_with_catalog(
    raw: &str,
    filter_ids: &BTreeSet<i32>,
    expr_ids: &BTreeSet<i32>,
) -> String {
    scan_h2n_expression_formula(raw, filter_ids, expr_ids, None)
}

fn scan_h2n_expression_formula(
    raw: &str,
    filter_ids: &BTreeSet<i32>,
    expr_ids: &BTreeSet<i32>,
    mut collect_ids: Option<&mut Vec<i32>>,
) -> String {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(raw.len() + 32);
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &raw[start..i];
            let lower = ident.to_ascii_lowercase();

            // Check if followed by `(` (ignoring whitespace)
            let mut j = i;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }

            let mapped_fn = if j < len && bytes[j] == b'(' {
                match lower.as_str() {
                    "value" => Some("Value"),
                    "cases" => Some("Cases"),
                    "opps" | "opportunities" => Some("Opps"),
                    "wonhandcases" | "wonanypotcases" => Some("WonHandCases"),
                    "wenttosdcases" | "wenttoshowdowncases" => Some("WentToSDCases"),
                    "wonhandatsdcases" | "wonatsdcases" | "wonshowdowncases" => {
                        Some("WonHandAtSDCases")
                    }
                    "losthandatsdcases" | "lostatsdcases" => Some("LostAtSDCases"),
                    "amountwon" => Some("AmountWon"),
                    "amountwoncurrency" => Some("AmountWonCurrency"),
                    "actionprofit" => Some("EVFromNodeBB"),
                    _ => None,
                }
            } else {
                None
            };

            if let Some(target_fn) = mapped_fn {
                // Find matching `)` for this single-arg stat reference call
                let arg_start = j + 1;
                let mut k = arg_start;
                while k < len && bytes[k] != b')' {
                    k += 1;
                }
                if k < len && bytes[k] == b')' {
                    let arg_raw = raw[arg_start..k].trim();
                    let arg_clean = arg_raw.trim_matches(|c| c == '"' || c == '\'');
                    out.push_str(target_fn);
                    out.push('(');
                    if let Ok(fid) = arg_clean.parse::<i32>() {
                        if let Some(ref mut list) = collect_ids {
                            if !list.contains(&fid) {
                                list.push(fid);
                            }
                        }
                        if !filter_ids.contains(&fid) && expr_ids.contains(&fid) {
                            out.push_str(&h2n_expr_stat_id(fid));
                        } else {
                            out.push_str(&h2n_filter_stat_id(fid));
                        }
                    } else {
                        out.push_str(arg_raw);
                    }
                    out.push(')');
                    i = k + 1;
                    continue;
                }
            }

            out.push_str(ident);
        } else {
            let ch = raw[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    out
}

/// Compiles a decoded H2N3 `ExpressionStatEntity` into an executable `pd_stats::ExpressionStatDef`.
pub fn compile_h2n_expression(
    expr: &ExpressionStatEntity,
) -> Result<ExpressionStatDef, CompileError> {
    let empty = BTreeSet::new();
    compile_h2n_expression_with_catalog(expr, &empty, &empty)
}

/// Compiles an H2N3 `ExpressionStatEntity` using known filter and expression ID catalogs so
/// expression-to-expression references bind cleanly to `h2n_e_<id>`.
pub fn compile_h2n_expression_with_catalog(
    expr: &ExpressionStatEntity,
    filter_ids: &BTreeSet<i32>,
    expr_ids: &BTreeSet<i32>,
) -> Result<ExpressionStatDef, CompileError> {
    let formula = expr.expression.formula.trim();
    if formula.is_empty() {
        return Err(CompileError::EmptyFormula {
            id: expr.header.id,
            name: expr.header.name.clone(),
        });
    }
    let translated = translate_h2n_expression_formula_with_catalog(formula, filter_ids, expr_ids);
    let stat_id = h2n_expr_stat_id(expr.header.id);
    let def = ExpressionStatDef::parse(stat_id, translated.clone()).map_err(|e| {
        CompileError::ExpressionParse {
            id: expr.header.id,
            name: expr.header.name.clone(),
            translated,
            reason: e.to_string(),
        }
    })?;
    Ok(def
        .with_description(expr.header.name.clone())
        .with_group("h2n3"))
}

// ============================================================================
// Full Popup Compilation & Live Evaluation Result Mapping
// ============================================================================

/// Compiles ALL resolved filters and expression stats inside an `ImportedPopup` into a
/// ready-to-execute `CompiledPopupBundle` containing a complete `pd_stats::StatRegistry`.
pub fn compile_h2n_popup(popup: &ImportedPopup) -> CompiledPopupBundle {
    let mut registry = StatRegistry::new();
    let mut filter_stat_ids = BTreeMap::new();
    let mut expr_stat_ids = BTreeMap::new();
    let mut stat_warnings: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut report = CompilationReport::default();

    let filter_id_set: BTreeSet<i32> = popup.filters.keys().copied().collect();
    let expr_id_set: BTreeSet<i32> = popup.expressions.keys().copied().collect();

    // 1. Compile all resolved H2N3 filters
    for (&fid, filter) in &popup.filters {
        let mut compiled = compile_h2n_filter(filter);
        if !compiled.notes.warnings.is_empty() {
            // Deduplicate warnings per stat while preserving encounter order.
            let mut dedup: Vec<String> = Vec::with_capacity(compiled.notes.warnings.len());
            for w in &compiled.notes.warnings {
                if !dedup.contains(w) {
                    dedup.push(w.clone());
                }
            }
            compiled.notes.warnings = dedup;
            report.filters_with_warnings += 1;
            for w in &compiled.notes.warnings {
                *report.warning_counts.entry(w.clone()).or_insert(0) += 1;
            }
            stat_warnings.insert(compiled.stat_id.clone(), compiled.notes.warnings.clone());
        }
        registry.register_plain(compiled.def);
        filter_stat_ids.insert(fid, compiled.stat_id);
        report.filters_compiled += 1;
    }

    // 2. Register stub "always-empty" plain stats for missing dependency filter IDs referenced by expressions
    // so expression evaluation returns honest `None` (`--` / `NO_DATA`) instead of aborting the whole popup!
    let mut missing_fids_set: BTreeSet<i32> = popup
        .missing_filter_ids
        .iter()
        .copied()
        .filter(|fid| !expr_id_set.contains(fid))
        .collect();
    for ex in popup.expressions.values() {
        for &dep_fid in &ex.expression.filter_ids {
            if !filter_stat_ids.contains_key(&dep_fid) && !expr_id_set.contains(&dep_fid) {
                missing_fids_set.insert(dep_fid);
            }
        }
    }
    for missing_fid in missing_fids_set {
        let sid = h2n_filter_stat_id(missing_fid);
        let stub = PlainStatDef::freq(
            sid.clone(),
            StatScope::Hand,
            Pred::False,
            Pred::False,
            format!("Missing H2N3 filter {missing_fid}"),
        )
        .with_group("h2n3_missing")
        .with_missing_stub(true);
        registry.register_plain(stub);
    }

    // 3. Compile all resolved H2N3 expression stats first (so forward expr->expr refs resolve before stubbing)
    let mut compiled_exprs = Vec::with_capacity(popup.expressions.len());
    for (&eid, expr) in &popup.expressions {
        match compile_h2n_expression_with_catalog(expr, &filter_id_set, &expr_id_set) {
            Ok(def) => {
                let sid = def.id.clone();
                registry.register_expression(def.clone());
                expr_stat_ids.insert(eid, sid);
                compiled_exprs.push(def);
                report.expressions_compiled += 1;
            }
            Err(CompileError::EmptyFormula { .. }) => {
                report.expressions_empty_stub += 1;
            }
            Err(CompileError::ExpressionParse {
                id, name, reason, ..
            }) => {
                report.expressions_failed += 1;
                report.failed_expressions.push((id, name, reason));
            }
        }
    }
    for def in &compiled_exprs {
        if let Ok(refs) = def.referenced_stat_ids() {
            for r in refs {
                if registry.get(&r).is_none() {
                    registry.register_plain(
                        PlainStatDef::freq(
                            r.clone(),
                            StatScope::Hand,
                            Pred::False,
                            Pred::False,
                            format!("Unresolved H2N3 ref {r}"),
                        )
                        .with_group("h2n3_missing")
                        .with_missing_stub(true),
                    );
                }
            }
        }
    }

    // 4. Collect per-page and popup-wide stat IDs
    let mut all_seen: BTreeSet<String> = BTreeSet::new();
    let mut all_stat_ids = Vec::new();
    let mut page_stat_ids = Vec::with_capacity(popup.pages.len());

    for page in &popup.pages {
        let mut p_seen: BTreeSet<String> = BTreeSet::new();
        let mut p_ids = Vec::new();
        for cell in &page.cells {
            let maybe_sid = match &cell.content {
                ImportedCellKind::FilterStat { filter_id, .. }
                | ImportedCellKind::HandsCounter { filter_id }
                | ImportedCellKind::PostflopDiagram { filter_id, .. }
                | ImportedCellKind::PreflopDiagram { filter_id, .. } => {
                    filter_stat_ids.get(filter_id).cloned()
                }
                ImportedCellKind::ExpressionStat { expression_id, .. } => {
                    expr_stat_ids.get(expression_id).cloned()
                }
                _ => None,
            };
            if let Some(sid) = maybe_sid {
                if p_seen.insert(sid.clone()) {
                    p_ids.push(sid.clone());
                }
                if all_seen.insert(sid.clone()) {
                    all_stat_ids.push(sid);
                }
            }
            if let Some(dep_id) = cell.color_ranges_dependency_id {
                let dep_sid = filter_stat_ids
                    .get(&dep_id)
                    .or_else(|| expr_stat_ids.get(&dep_id))
                    .cloned();
                if let Some(sid) = dep_sid {
                    if p_seen.insert(sid.clone()) {
                        p_ids.push(sid.clone());
                    }
                    if all_seen.insert(sid.clone()) {
                        all_stat_ids.push(sid);
                    }
                }
            }
        }
        page_stat_ids.push(p_ids);
    }

    CompiledPopupBundle {
        popup_id: popup.id.clone(),
        popup_name: popup.name.clone(),
        registry,
        filter_stat_ids,
        expr_stat_ids,
        page_stat_ids,
        all_stat_ids,
        stat_warnings,
        report,
    }
}

/// Converts a `HashMap<String, StatResult>` returned by `pd_stats::StatEngine::compute(...)`
/// into a `PopupEvalContext` ready for UI rendering and native `.xlsx` export (preserving `--` honesty!).
pub fn popup_eval_context_from_results(
    bundle: &CompiledPopupBundle,
    results: &HashMap<String, StatResult>,
) -> PopupEvalContext {
    let mut ctx = PopupEvalContext::default();

    for (&fid, sid) in &bundle.filter_stat_ids {
        if let Some(r) = results.get(sid) {
            let ev = if r.opps == 0 {
                StatEvalValue::no_data()
            } else {
                StatEvalValue {
                    value: r.value,
                    actions: Some(r.actions),
                    opportunities: Some(r.opps),
                    metric: MetricKind::FrequencyPct,
                }
            };
            ctx.by_filter_id.insert(fid, ev);
        }
    }

    for (&eid, sid) in &bundle.expr_stat_ids {
        if let Some(r) = results.get(sid) {
            let ev = match r.value {
                Some(v) if v.is_finite() => StatEvalValue {
                    value: Some(v),
                    actions: None,
                    opportunities: None,
                    metric: MetricKind::RawNumber,
                },
                _ => StatEvalValue::no_data(),
            };
            ctx.by_expression_id.insert(eid, ev);
        }
    }

    ctx
}

#[cfg(test)]
mod tests_v5078 {
    use super::*;
    use crate::schema::{ActionInFilter, ActionRow, H2nActionType, H2nStreet, StreetFilter};

    #[test]
    fn v5078_k22_prior_combos_capped_emits_warning_with_dropped_count() {
        let mk_branch = |player_id: i32| ActionRow {
            actions: vec![ActionInFilter {
                action_type: H2nActionType::Call,
                is_players_action: false,
                player_id: Some(player_id),
                ..Default::default()
            }],
        };
        let pre = StreetFilter {
            street: H2nStreet::Pre,
            details: None,
            branches: (1..=9).map(mk_branch).collect(),
        };
        let flop = StreetFilter {
            street: H2nStreet::Flop,
            details: None,
            branches: (1..=9).map(mk_branch).collect(),
        };
        let mut slots = HashMap::new();
        let mut notes = FilterCompileNotes::default();
        let combos = build_prior_combos(&[&pre, &flop], &mut slots, &mut notes);
        assert_eq!(combos.len(), 64);
        assert!(
            notes.warnings.iter().any(|w| w == "prior_combos_capped:max=64,dropped=17"),
            "expected dropped=17 warning, got {:?}",
            notes.warnings
        );
    }
}
