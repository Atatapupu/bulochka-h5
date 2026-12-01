//! Shared declarative compiler for user-created plain and expression stats.
//!
//! Used identically by `pd-server` (`/api/stats/preview`, `/api/stats/custom`, popup registries)
//! and `pd-ffi` (`pokerdesk.dll`), guaranteeing 100% consistent stat definitions across UI, HTTP API,
//! and Python research scripts.

use crate::distributions::SizingBasis;
use crate::error::{Result, StatsError};
use crate::vm::{
    pos_bit, ActionMask, CmpOp, ExpressionStatDef, LineAnchor, LinePattern, NumericField,
    PlainStatDef, PotType, Pred, StatRegistry, StatScope,
};
use pd_equity::classify::{board_bits, HandClass, PostflopCategory};
use pd_model::{Position, Street};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct PlainBuilderSpec {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub positions: Vec<String>,
    #[serde(default)]
    pub villain_positions: Vec<String>,
    #[serde(default)]
    pub opener_positions: Vec<String>,
    #[serde(default)]
    pub aggressor_positions: Vec<String>,
    #[serde(default)]
    pub pot_types: Vec<String>,
    #[serde(default)]
    pub ip_mode: Option<String>,
    #[serde(default)]
    pub players_mode: Option<String>,
    #[serde(default)]
    pub line_dsl: Option<String>,
    #[serde(default)]
    pub line_street: Option<String>,
    #[serde(default)]
    pub line_anchor: Option<String>,
    #[serde(default)]
    pub cross_street: bool,
    #[serde(default)]
    pub field_comparisons: Vec<String>,
    #[serde(default)]
    pub action_kinds: Vec<String>,
    #[serde(default)]
    pub sizing_basis: Option<String>,
    #[serde(default)]
    pub min_size_bp: Option<i64>,
    #[serde(default)]
    pub max_size_bp: Option<i64>,
    #[serde(default)]
    pub only_allin: bool,
    #[serde(default)]
    pub exclude_allin: bool,
    #[serde(default)]
    pub is_pfa: Option<bool>,
    #[serde(default)]
    pub facing_allin: Option<bool>,
    #[serde(default)]
    pub raise_available: Option<bool>,
    #[serde(default)]
    pub game_format: Option<String>,
    #[serde(default)]
    pub board_textures: Vec<String>,
    #[serde(default)]
    pub hand_classes: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExpressionBuilderSpec {
    #[serde(default)]
    pub id: Option<String>,
    pub formula: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CustomStatStoredSpec {
    pub kind: String,
    #[serde(default)]
    pub plain: Option<PlainBuilderSpec>,
    #[serde(default)]
    pub expression: Option<ExpressionBuilderSpec>,
}

fn parse_position_str(s: &str) -> Result<Position> {
    match s.trim().to_ascii_uppercase().as_str() {
        "SB" => Ok(Position::Sb),
        "BB" => Ok(Position::Bb),
        "UTG" | "EP" => Ok(Position::Utg),
        "UTG+1" | "UTG1" | "EP1" => Ok(Position::Utg1),
        "UTG+2" | "UTG2" | "EP2" => Ok(Position::Utg2),
        "LJ" | "MP" => Ok(Position::Lj),
        "HJ" | "MP1" => Ok(Position::Hj),
        "CO" => Ok(Position::Co),
        "BTN" | "BU" => Ok(Position::Btn),
        "UNK" | "UNKNOWN" => Ok(Position::Unknown),
        other => Err(StatsError::ParseError(format!("unknown position '{other}'"))),
    }
}

fn parse_pos_mask(positions: &[String]) -> Result<u16> {
    let mut mask = 0u16;
    for p in positions {
        mask |= pos_bit(parse_position_str(p)?);
    }
    Ok(mask)
}

fn parse_street_opt(s: &str) -> Result<Street> {
    match s.trim().to_ascii_lowercase().as_str() {
        "pre" | "preflop" => Ok(Street::Preflop),
        "flop" => Ok(Street::Flop),
        "turn" => Ok(Street::Turn),
        "river" => Ok(Street::River),
        other => Err(StatsError::ParseError(format!("unknown street '{other}'"))),
    }
}

fn parse_sizing_basis_str(s: &str) -> Result<SizingBasis> {
    match s.trim().to_ascii_lowercase().as_str() {
        "amount_to_pot" | "pot" | "pct_pot" => Ok(SizingBasis::AmountToPot),
        "amount_to_initial_pot" | "init_pot" | "pct_init" => Ok(SizingBasis::AmountToInitialPot),
        "amount_to_prev_action" | "prev" | "x_prev" => Ok(SizingBasis::AmountToPrevAction),
        "pl_pot_pct" => Ok(SizingBasis::PlPotPct),
        "in_bb" | "bb" => Ok(SizingBasis::InBB),
        other => Err(StatsError::ParseError(format!(
            "unknown sizing_basis '{other}'"
        ))),
    }
}

fn parse_board_texture_bit(slug: &str) -> Result<u32> {
    match slug.trim().to_ascii_lowercase().as_str() {
        "has_flop" => Ok(board_bits::HAS_FLOP),
        "paired" | "flop_paired" => Ok(board_bits::FLOP_PAIRED),
        "trips" | "flop_trips" => Ok(board_bits::FLOP_TRIPS),
        "monotone" | "flop_monotone" => Ok(board_bits::FLOP_MONOTONE),
        "two_tone" | "flop_two_tone" | "twotone" => Ok(board_bits::FLOP_TWO_TONE),
        "rainbow" | "flop_rainbow" => Ok(board_bits::FLOP_RAINBOW),
        "ace_high" | "flop_ace_high" => Ok(board_bits::FLOP_ACE_HIGH),
        "king_high" | "flop_king_high" => Ok(board_bits::FLOP_KING_HIGH),
        "queen_high" | "flop_queen_high" => Ok(board_bits::FLOP_QUEEN_HIGH),
        "jt_high" | "flop_jt_high" | "flop_jack_ten_high" => Ok(board_bits::FLOP_JACK_TEN_HIGH),
        "low" | "flop_low" => Ok(board_bits::FLOP_LOW),
        "broadway_2plus" | "flop_broadway_2plus" => Ok(board_bits::FLOP_BROADWAY_2PLUS),
        "straight_draw" | "flop_straight_draw" => Ok(board_bits::FLOP_STRAIGHT_DRAW),
        "connected" | "flop_connected" => Ok(board_bits::FLOP_CONNECTED),
        "scattered" | "flop_scattered" | "dry" => Ok(board_bits::FLOP_SCATTERED),
        "paired_high" | "flop_paired_high" => Ok(board_bits::FLOP_PAIRED_HIGH),
        "has_turn" => Ok(board_bits::HAS_TURN),
        "turn_overcard" => Ok(board_bits::TURN_OVERCARD),
        "turn_pairs_board" => Ok(board_bits::TURN_PAIRS_BOARD),
        "turn_flush_complete" => Ok(board_bits::TURN_FLUSH_COMPLETE),
        "turn_four_flush" => Ok(board_bits::TURN_FOUR_FLUSH),
        "turn_straight_change" => Ok(board_bits::TURN_STRAIGHT_CHANGE),
        "turn_double_paired" => Ok(board_bits::TURN_DOUBLE_PAIRED),
        "turn_brings_fd" => Ok(board_bits::TURN_BRINGS_FD),
        "has_river" => Ok(board_bits::HAS_RIVER),
        "river_overcard" => Ok(board_bits::RIVER_OVERCARD),
        "river_pairs_board" => Ok(board_bits::RIVER_PAIRS_BOARD),
        "river_flush_complete" => Ok(board_bits::RIVER_FLUSH_COMPLETE),
        "river_four_flush" => Ok(board_bits::RIVER_FOUR_FLUSH),
        "river_straight_change" => Ok(board_bits::RIVER_STRAIGHT_CHANGE),
        "river_four_straight" => Ok(board_bits::RIVER_FOUR_STRAIGHT),
        "river_double_paired_or_trips" => Ok(board_bits::RIVER_DOUBLE_PAIRED_OR_TRIPS),
        other => Err(StatsError::ParseError(format!(
            "unknown board_texture '{other}'"
        ))),
    }
}

/// Build a canonical [`PlainStatDef`] from a [`PlainBuilderSpec`].
pub fn build_plain_stat_from_spec(spec: &PlainBuilderSpec) -> Result<PlainStatDef> {
    let id = spec
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("CUSTOM_PREVIEW")
        .to_string();

    let scope = match spec
        .scope
        .as_deref()
        .unwrap_or("Flop")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "hand" => StatScope::Hand,
        "preflop" | "pre" => StatScope::Preflop,
        "flop" => StatScope::Flop,
        "turn" => StatScope::Turn,
        "river" => StatScope::River,
        "postflop" => StatScope::Postflop,
        "any" | "anydecision" | "any_decision" | "anystreet" | "any_street" => {
            StatScope::AnyDecision
        }
        other => return Err(StatsError::ParseError(format!("unknown scope '{other}'"))),
    };

    let scope_street = match scope {
        StatScope::Preflop => Some(Street::Preflop),
        StatScope::Flop => Some(Street::Flop),
        StatScope::Turn => Some(Street::Turn),
        StatScope::River => Some(Street::River),
        _ => None,
    };

    let mut opp_preds: Vec<Pred> = Vec::new();
    if !spec.positions.is_empty() {
        opp_preds.push(Pred::HeroPosIn(parse_pos_mask(&spec.positions)?));
    }
    if !spec.villain_positions.is_empty() {
        opp_preds.push(Pred::OppPosIn(parse_pos_mask(&spec.villain_positions)?));
    }
    if !spec.opener_positions.is_empty() {
        opp_preds.push(Pred::OpenerPosIn(parse_pos_mask(&spec.opener_positions)?));
    }
    if !spec.aggressor_positions.is_empty() {
        opp_preds.push(Pred::AggrPosIn(parse_pos_mask(&spec.aggressor_positions)?));
    }
    if !spec.pot_types.is_empty() {
        let mut pt_or = Vec::with_capacity(spec.pot_types.len());
        for pt in &spec.pot_types {
            let parsed = match pt.trim().to_ascii_lowercase().as_str() {
                "limp" => PotType::Limp,
                "srp" => PotType::Srp,
                "iso" => PotType::Iso,
                "3bp" | "threebetpot" | "three_bet_pot" => PotType::ThreeBetPot,
                "4bp" | "fourbetpluspot" | "four_bet_plus_pot" => PotType::FourBetPlusPot,
                other => return Err(StatsError::ParseError(format!("unknown pot_type '{other}'"))),
            };
            pt_or.push(Pred::PotTypeIs(parsed));
        }
        opp_preds.push(if pt_or.len() == 1 {
            pt_or.pop().unwrap()
        } else {
            Pred::Or(pt_or)
        });
    }
    if let Some(ref ip) = spec.ip_mode {
        match ip.trim().to_ascii_lowercase().as_str() {
            "ip" => opp_preds.push(Pred::IsIpAll),
            "oop" => opp_preds.push(Pred::IsOopAll),
            "mid" | "middle" => opp_preds.push(Pred::IsRelMid),
            "" | "any" => {}
            other => return Err(StatsError::ParseError(format!("unknown ip_mode '{other}'"))),
        }
    }
    if let Some(ref pm) = spec.players_mode {
        match pm.trim().to_ascii_lowercase().as_str() {
            "hu" | "heads_up" => opp_preds.push(Pred::IsHuStreet),
            "multiway" | "mw" => opp_preds.push(Pred::not(Pred::IsHuStreet)),
            "" | "any" => {}
            other => {
                return Err(StatsError::ParseError(format!(
                    "unknown players_mode '{other}'"
                )))
            }
        }
    }
    if let Some(pfa) = spec.is_pfa {
        opp_preds.push(if pfa { Pred::IsPfa } else { Pred::not(Pred::IsPfa) });
    }
    if let Some(fa) = spec.facing_allin {
        opp_preds.push(if fa {
            Pred::FacingAllIn
        } else {
            Pred::not(Pred::FacingAllIn)
        });
    }
    if let Some(ra) = spec.raise_available {
        opp_preds.push(if ra {
            Pred::RaiseAvail
        } else {
            Pred::not(Pred::RaiseAvail)
        });
    }
    if let Some(ref gf) = spec.game_format {
        match gf.trim().to_ascii_lowercase().as_str() {
            "cash" => opp_preds.push(Pred::IsCash),
            "mtt" | "tournament" | "sng" => opp_preds.push(Pred::IsTournament),
            "pko" => opp_preds.push(Pred::IsPko),
            "" | "any" => {}
            other => {
                return Err(StatsError::ParseError(format!(
                    "unknown game_format '{other}'"
                )))
            }
        }
    }

    if !spec.board_textures.is_empty() {
        let mut mask = 0u32;
        for tex in &spec.board_textures {
            let trimmed = tex.trim();
            if !trimmed.is_empty() {
                mask |= parse_board_texture_bit(trimmed)?;
            }
        }
        if mask != 0 {
            opp_preds.push(Pred::BoardTextureAll(mask));
        }
    }

    if !spec.hand_classes.is_empty() {
        let mut class_mask = 0u16;
        let mut cat_mask = 0u8;
        let mut draw_preds: Vec<Pred> = Vec::new();
        for cls in &spec.hand_classes {
            match cls.trim().to_ascii_lowercase().as_str() {
                "air" => {
                    class_mask |= (1 << HandClass::Air as u8)
                        | (1 << HandClass::AirOneOver as u8)
                        | (1 << HandClass::AirTwoOver as u8);
                }
                "air_1_over" => class_mask |= 1 << HandClass::AirOneOver as u8,
                "air_2_over" => class_mask |= 1 << HandClass::AirTwoOver as u8,
                "underpair" => class_mask |= 1 << HandClass::Underpair as u8,
                "weak_pair" => {
                    class_mask |= (1 << HandClass::Underpair as u8)
                        | (1 << HandClass::WeakPair as u8)
                        | (1 << HandClass::ThirdPair as u8)
                        | (1 << HandClass::SecondPair as u8);
                }
                "third_pair" => class_mask |= 1 << HandClass::ThirdPair as u8,
                "second_pair" => class_mask |= 1 << HandClass::SecondPair as u8,
                "top_pair" => {
                    class_mask |= (1 << HandClass::TopPairWeakKicker as u8)
                        | (1 << HandClass::TopPairStrongKicker as u8);
                }
                "top_pair_weak" => class_mask |= 1 << HandClass::TopPairWeakKicker as u8,
                "top_pair_strong" => class_mask |= 1 << HandClass::TopPairStrongKicker as u8,
                "overpair" => class_mask |= 1 << HandClass::Overpair as u8,
                "two_pair" => class_mask |= 1 << HandClass::TwoPair as u8,
                "trips" => class_mask |= 1 << HandClass::Trips as u8,
                "set" | "set_or_trips" => {
                    class_mask |= (1 << HandClass::Trips as u8) | (1 << HandClass::Set as u8);
                }
                "straight" => class_mask |= 1 << HandClass::Straight as u8,
                "flush" => class_mask |= 1 << HandClass::Flush as u8,
                "full_house" | "quads" | "full_house_plus" => {
                    class_mask |= 1 << HandClass::FullHousePlus as u8;
                }
                "flush_draw" | "fd" => draw_preds.push(Pred::HasFlushDraw),
                "oesd" => draw_preds.push(Pred::HasOesd),
                "gutshot" => draw_preds.push(Pred::HasGutshot),
                "draw" => cat_mask |= 1 << (PostflopCategory::Draw as u8),
                "weak" => cat_mask |= 1 << (PostflopCategory::Weak as u8),
                "medium" => cat_mask |= 1 << (PostflopCategory::Medium as u8),
                "strong" => cat_mask |= 1 << (PostflopCategory::Strong as u8),
                "monster" => cat_mask |= 1 << (PostflopCategory::Monster as u8),
                other => {
                    return Err(StatsError::ParseError(format!(
                        "unknown hand_class '{other}'"
                    )))
                }
            }
        }
        let mut or_parts = Vec::new();
        if class_mask != 0 {
            or_parts.push(Pred::HandClassIn(class_mask));
        }
        if cat_mask != 0 {
            or_parts.push(Pred::PostflopCategoryIn(cat_mask));
        }
        or_parts.extend(draw_preds);
        if or_parts.len() == 1 {
            opp_preds.push(or_parts.pop().unwrap());
        } else if !or_parts.is_empty() {
            opp_preds.push(Pred::Or(or_parts));
        }
    }

    let explicit_line_street = match spec.line_street.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(parse_street_opt(s)?),
        _ => None,
    };

    if let Some(ref dsl) = spec.line_dsl {
        let trimmed = dsl.trim();
        if !trimmed.is_empty() {
            let anchor = match spec
                .line_anchor
                .as_deref()
                .unwrap_or("Suffix")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "suffix" => LineAnchor::Suffix,
                "exact" => LineAnchor::Exact,
                "prefix" => LineAnchor::Prefix,
                "contains" => LineAnchor::Contains,
                "contiguous" => LineAnchor::Contiguous,
                "cross_street_contiguous_suffix" | "crossstreetcontiguoussuffix" => {
                    LineAnchor::CrossStreetContiguousSuffix
                }
                "subsequence" => LineAnchor::Subsequence,
                "exact_then_opp_calls" | "exactthenoppcalls" => LineAnchor::ExactThenOppCalls,
                other => {
                    return Err(StatsError::ParseError(format!(
                        "unknown line_anchor '{other}'"
                    )))
                }
            };
            let mut pat = LinePattern::parse_dsl(trimmed, explicit_line_street, anchor)?;
            if !pat.steps.is_empty() {
                if explicit_line_street.is_some() {
                    pat.street = explicit_line_street;
                    pat.cross_street = false;
                } else {
                    let all_have_street = pat.steps.iter().all(|s| s.street.is_some());
                    let mut single_st: Option<Street> = None;
                    let mut multi_streets = false;
                    if all_have_street {
                        for step in &pat.steps {
                            match (single_st, step.street) {
                                (None, Some(s)) => single_st = Some(s),
                                (Some(prev), Some(s)) if prev != s => {
                                    multi_streets = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                    if all_have_street && !multi_streets && !spec.cross_street {
                        if single_st != scope_street {
                            pat.street = single_st;
                        }
                        pat.cross_street = false;
                    } else {
                        pat.cross_street = pat.cross_street || spec.cross_street;
                    }
                }
                opp_preds.push(Pred::LineMatch(pat));
            }
        }
    }

    for cmp_str in &spec.field_comparisons {
        let t = cmp_str.trim();
        if !t.is_empty() {
            opp_preds.push(Pred::cmp_expr(t)?);
        }
    }

    let opp = if opp_preds.is_empty() {
        Pred::True
    } else if opp_preds.len() == 1 {
        opp_preds.pop().unwrap()
    } else {
        Pred::And(opp_preds)
    };

    let mut act_preds: Vec<Pred> = Vec::new();
    if !spec.action_kinds.is_empty() {
        let mut mask = ActionMask(0);
        let mut include_allin = false;
        for ak in &spec.action_kinds {
            let m = match ak.trim().to_ascii_lowercase().as_str() {
                "fold" | "f" => ActionMask::FOLD,
                "check" | "x" => ActionMask::CHECK,
                "call" | "c" => ActionMask::CALL,
                "bet" | "b" => ActionMask::BET,
                "raise" | "r" => ActionMask::RAISE,
                "bet_or_raise" | "aggr" => ActionMask::BET_OR_RAISE,
                "allin" | "all_in" => {
                    include_allin = true;
                    ActionMask(0)
                }
                other => {
                    return Err(StatsError::ParseError(format!(
                        "unknown action_kind '{other}'"
                    )))
                }
            };
            mask = mask.union(m);
        }
        if mask.0 != 0 && include_allin {
            act_preds.push(Pred::Or(vec![Pred::ActionIs(mask), Pred::IsModeAllIn]));
        } else if mask.0 != 0 {
            act_preds.push(Pred::ActionIs(mask));
        } else if include_allin {
            act_preds.push(Pred::IsModeAllIn);
        }
    }
    if spec.only_allin {
        act_preds.push(Pred::IsModeAllIn);
    }
    if spec.exclude_allin {
        act_preds.push(Pred::not(Pred::IsModeAllIn));
    }
    if spec.min_size_bp.is_some() || spec.max_size_bp.is_some() {
        let basis = match spec.sizing_basis.as_deref() {
            Some(s) if !s.trim().is_empty() => parse_sizing_basis_str(s)?,
            _ => SizingBasis::AmountToPot,
        };
        let (field, scale) = match basis {
            SizingBasis::AmountToPot => (NumericField::SizeToPotBp, 1.0),
            SizingBasis::AmountToInitialPot => (NumericField::SizeToInitialPotBp, 1.0),
            SizingBasis::AmountToPrevAction => (NumericField::SizeToPrevActionBp, 1.0),
            SizingBasis::PlPotPct => (NumericField::SizePlPotPctBp, 1.0),
            SizingBasis::InBB => (NumericField::TotalStreetBetBb, 10_000.0),
        };
        if let Some(lo) = spec.min_size_bp {
            act_preds.push(Pred::cmp_field(field, CmpOp::Ge, (lo as f64) / scale));
        }
        if let Some(hi) = spec.max_size_bp {
            act_preds.push(Pred::cmp_field(field, CmpOp::Lt, (hi as f64) / scale));
        }
    }

    let act = if act_preds.is_empty() {
        Pred::True
    } else if act_preds.len() == 1 {
        act_preds.pop().unwrap()
    } else {
        Pred::And(act_preds)
    };

    let desc = spec
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Custom Stat Builder stat");

    Ok(PlainStatDef::freq(id, scope, opp, act, desc))
}

/// Compile a single stored custom stat JSON spec into `reg`.
pub fn compile_custom_stat_spec_into_registry(
    reg: &mut StatRegistry,
    stat_id: &str,
    spec_json: &str,
) -> Result<()> {
    let spec: CustomStatStoredSpec = serde_json::from_str(spec_json)
        .map_err(|e| StatsError::ParseError(format!("invalid custom stat JSON for '{stat_id}': {e}")))?;
    match spec.kind.trim().to_ascii_lowercase().as_str() {
        "expression" | "expr" => {
            let espec = spec.expression.ok_or_else(|| {
                StatsError::ParseError("expression payload required for kind='expression'".into())
            })?;
            let mut def = ExpressionStatDef::parse(stat_id, &espec.formula)?;
            def.group = "Custom".to_string();
            reg.register_expression(def);
        }
        _ => {
            let mut pspec = spec.plain.ok_or_else(|| {
                StatsError::ParseError("plain payload required for kind='plain'".into())
            })?;
            pspec.id = Some(stat_id.to_string());
            let mut def = build_plain_stat_from_spec(&pspec)?;
            def.group = "Custom".to_string();
            reg.register_plain(def);
        }
    }
    Ok(())
}

/// Compile a batch of custom stats in two passes (plain stats first, then expression stats)
/// so expression stats referencing custom plain stats resolve regardless of ordering.
pub fn compile_custom_stats_two_pass<'a>(
    reg: &mut StatRegistry,
    specs: &[(&'a str, &'a str)],
) {
    let mut exprs: Vec<(&'a str, CustomStatStoredSpec)> = Vec::new();
    for &(stat_id, spec_json) in specs {
        let Ok(spec) = serde_json::from_str::<CustomStatStoredSpec>(spec_json) else {
            continue;
        };
        if matches!(
            spec.kind.trim().to_ascii_lowercase().as_str(),
            "expression" | "expr"
        ) {
            exprs.push((stat_id, spec));
        } else if let Some(mut pspec) = spec.plain {
            pspec.id = Some(stat_id.to_string());
            if let Ok(mut def) = build_plain_stat_from_spec(&pspec) {
                def.group = "Custom".to_string();
                reg.register_plain(def);
            }
        }
    }
    for (stat_id, spec) in exprs {
        if let Some(espec) = spec.expression {
            if let Ok(mut def) = ExpressionStatDef::parse(stat_id, &espec.formula) {
                def.group = "Custom".to_string();
                reg.register_expression(def);
            }
        }
    }
}
