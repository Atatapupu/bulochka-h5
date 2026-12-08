//! Shared declarative compiler for user-created plain and expression stats.
//!
//! Used identically by `pd-server` (`/api/stats/preview`, `/api/stats/custom`, popup registries)
//! and `pd-ffi` (`pokerdesk.dll`), guaranteeing 100% consistent stat definitions across UI, HTTP API,
//! and Python research scripts.

use crate::distributions::SizingBasis;
use crate::error::{Result, StatsError};
use crate::vm::{
    pos_bit, ActionMask, CmpOp, ExpressionStatDef, HeroPrevMatch, LineAnchor, LinePattern,
    NumericField, PlainStatDef, PotType, Pred, StatRegistry, StatScope,
};
use pd_equity::classify::{board_bits, HandClass, PostflopCategory};
use pd_model::{Position, Street};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SizeRangeSpec {
    #[serde(default)]
    pub min_bp: Option<i64>,
    #[serde(default)]
    pub max_bp: Option<i64>,
    #[serde(default)]
    pub basis: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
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
    pub size_ranges_bp: Vec<SizeRangeSpec>,
    #[serde(default)]
    pub only_allin: bool,
    #[serde(default)]
    pub exclude_allin: bool,
    #[serde(default)]
    pub is_pfa: Option<bool>,
    #[serde(default)]
    pub unopened: Option<bool>,
    #[serde(default)]
    pub open_first_in: Option<bool>,
    #[serde(default)]
    pub aggr_is_pfa: Option<bool>,
    #[serde(default)]
    pub hero_prev_on_street: Option<String>,
    #[serde(default)]
    pub facing_allin: Option<bool>,
    #[serde(default)]
    pub raise_available: Option<bool>,
    #[serde(default)]
    pub raise_nonallin_available: Option<bool>,
    #[serde(default)]
    pub has_hole_cards: Option<bool>,
    #[serde(default)]
    pub game_format: Option<String>,
    #[serde(default)]
    pub board_textures: Vec<String>,
    #[serde(default)]
    pub board_textures_mode: Option<String>,
    #[serde(default)]
    pub exclude_board_textures: Vec<String>,
    #[serde(default)]
    pub hand_classes: Vec<String>,
    #[serde(default)]
    pub hand_classes_mode: Option<String>,
    #[serde(default)]
    pub exclude_hand_classes: Vec<String>,
    #[serde(default)]
    pub combo_ranges: Vec<String>,
    #[serde(default)]
    pub exclude_combo_ranges: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpressionBuilderSpec {
    #[serde(default)]
    pub id: Option<String>,
    pub formula: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
        "EP" => Ok(Position::Ep),
        "EP1" | "UTG" => Ok(Position::Utg),
        "EP2" | "UTG+1" | "UTG1" => Ok(Position::Utg1),
        "MP" | "UTG+2" | "UTG2" => Ok(Position::Utg2),
        "LJ" => Ok(Position::Lj),
        "HJ" | "MP1" | "MP2" => Ok(Position::Hj),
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

#[derive(Copy, Clone)]
enum BoardTexSpec {
    Bit(u32),
    AllNone { require_all: u32, forbid_any: u32 },
    Any(u32),
}

impl BoardTexSpec {
    fn to_pred(self) -> Pred {
        match self {
            Self::Bit(b) => Pred::BoardTextureAll(b),
            Self::AllNone {
                require_all,
                forbid_any,
            } => Pred::and(vec![
                Pred::BoardTextureAll(require_all),
                Pred::BoardTextureNone(forbid_any),
            ]),
            Self::Any(m) => Pred::BoardTextureAny(m),
        }
    }
}

const FLOP_HIGH_CARD_AXIS: u32 = board_bits::FLOP_ACE_HIGH
    | board_bits::FLOP_KING_HIGH
    | board_bits::FLOP_QUEEN_HIGH
    | board_bits::FLOP_JACK_TEN_HIGH
    | board_bits::FLOP_LOW;

const FLOP_SUIT_AXIS: u32 =
    board_bits::FLOP_RAINBOW | board_bits::FLOP_TWO_TONE | board_bits::FLOP_MONOTONE;

const TURN_BLANK_FORBID: u32 = board_bits::TURN_OVERCARD
    | board_bits::TURN_PAIRS_BOARD
    | board_bits::TURN_FLUSH_COMPLETE
    | board_bits::TURN_FOUR_FLUSH
    | board_bits::TURN_STRAIGHT_CHANGE;

const RIVER_BLANK_FORBID: u32 = board_bits::RIVER_OVERCARD
    | board_bits::RIVER_PAIRS_BOARD
    | board_bits::RIVER_FLUSH_COMPLETE
    | board_bits::RIVER_FOUR_FLUSH
    | board_bits::RIVER_STRAIGHT_CHANGE;

fn parse_board_texture_spec(slug: &str) -> Result<BoardTexSpec> {
    match slug.trim().to_ascii_lowercase().as_str() {
        "has_flop" => Ok(BoardTexSpec::Bit(board_bits::HAS_FLOP)),
        "paired" | "flop_paired" => Ok(BoardTexSpec::Bit(board_bits::FLOP_PAIRED)),
        "trips" | "flop_trips" => Ok(BoardTexSpec::Bit(board_bits::FLOP_TRIPS)),
        "monotone" | "flop_monotone" => Ok(BoardTexSpec::Bit(board_bits::FLOP_MONOTONE)),
        "two_tone" | "flop_two_tone" | "twotone" => {
            Ok(BoardTexSpec::Bit(board_bits::FLOP_TWO_TONE))
        }
        "rainbow" | "flop_rainbow" => Ok(BoardTexSpec::Bit(board_bits::FLOP_RAINBOW)),
        "ace_high" | "flop_ace_high" => Ok(BoardTexSpec::Bit(board_bits::FLOP_ACE_HIGH)),
        "king_high" | "flop_king_high" => Ok(BoardTexSpec::Bit(board_bits::FLOP_KING_HIGH)),
        "queen_high" | "flop_queen_high" => Ok(BoardTexSpec::Bit(board_bits::FLOP_QUEEN_HIGH)),
        "jt_high" | "flop_jt_high" | "flop_jack_ten_high" => {
            Ok(BoardTexSpec::Bit(board_bits::FLOP_JACK_TEN_HIGH))
        }
        "low" | "flop_low" => Ok(BoardTexSpec::Bit(board_bits::FLOP_LOW)),
        "broadway_2plus" | "flop_broadway_2plus" => {
            Ok(BoardTexSpec::Bit(board_bits::FLOP_BROADWAY_2PLUS))
        }
        "straight_draw" | "flop_straight_draw" => {
            Ok(BoardTexSpec::Bit(board_bits::FLOP_STRAIGHT_DRAW))
        }
        "connected" | "flop_connected" => Ok(BoardTexSpec::Bit(board_bits::FLOP_CONNECTED)),
        "scattered" | "flop_scattered" | "dry" => Ok(BoardTexSpec::Bit(board_bits::FLOP_SCATTERED)),
        "paired_high" | "flop_paired_high" => Ok(BoardTexSpec::Bit(board_bits::FLOP_PAIRED_HIGH)),
        "has_turn" => Ok(BoardTexSpec::Bit(board_bits::HAS_TURN)),
        "turn_overcard" => Ok(BoardTexSpec::Bit(board_bits::TURN_OVERCARD)),
        "turn_pairs_board" => Ok(BoardTexSpec::Bit(board_bits::TURN_PAIRS_BOARD)),
        "turn_flush_complete" => Ok(BoardTexSpec::Bit(board_bits::TURN_FLUSH_COMPLETE)),
        "turn_four_flush" => Ok(BoardTexSpec::Bit(board_bits::TURN_FOUR_FLUSH)),
        "turn_straight_change" => Ok(BoardTexSpec::Bit(board_bits::TURN_STRAIGHT_CHANGE)),
        "turn_double_paired" => Ok(BoardTexSpec::Bit(board_bits::TURN_DOUBLE_PAIRED)),
        "turn_brings_fd" => Ok(BoardTexSpec::Bit(board_bits::TURN_BRINGS_FD)),
        "has_river" => Ok(BoardTexSpec::Bit(board_bits::HAS_RIVER)),
        "river_overcard" => Ok(BoardTexSpec::Bit(board_bits::RIVER_OVERCARD)),
        "river_pairs_board" => Ok(BoardTexSpec::Bit(board_bits::RIVER_PAIRS_BOARD)),
        "river_flush_complete" => Ok(BoardTexSpec::Bit(board_bits::RIVER_FLUSH_COMPLETE)),
        "river_four_flush" => Ok(BoardTexSpec::Bit(board_bits::RIVER_FOUR_FLUSH)),
        "river_straight_change" => Ok(BoardTexSpec::Bit(board_bits::RIVER_STRAIGHT_CHANGE)),
        "river_four_straight" => Ok(BoardTexSpec::Bit(board_bits::RIVER_FOUR_STRAIGHT)),
        "river_double_paired_or_trips" => {
            Ok(BoardTexSpec::Bit(board_bits::RIVER_DOUBLE_PAIRED_OR_TRIPS))
        }
        // Virtual positive tags (require street presence bit so preflop hands never falsely match)
        "unpaired" | "flop_unpaired" => Ok(BoardTexSpec::AllNone {
            require_all: board_bits::HAS_FLOP,
            forbid_any: board_bits::FLOP_PAIRED,
        }),
        "not_monotone" | "flop_not_monotone" => Ok(BoardTexSpec::Any(
            board_bits::FLOP_RAINBOW | board_bits::FLOP_TWO_TONE,
        )),
        "no_flush_draw" | "flop_no_flush_draw" => Ok(BoardTexSpec::AllNone {
            require_all: board_bits::HAS_FLOP,
            forbid_any: board_bits::FLOP_TWO_TONE,
        }),
        "no_straight_draw" | "flop_no_straight_draw" => Ok(BoardTexSpec::AllNone {
            require_all: board_bits::HAS_FLOP,
            forbid_any: board_bits::FLOP_STRAIGHT_DRAW,
        }),
        "turn_blank" => Ok(BoardTexSpec::AllNone {
            require_all: board_bits::HAS_TURN,
            forbid_any: TURN_BLANK_FORBID,
        }),
        "river_blank" => Ok(BoardTexSpec::AllNone {
            require_all: board_bits::HAS_RIVER,
            forbid_any: RIVER_BLANK_FORBID,
        }),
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

    let raw_scope = spec
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let scope = match raw_scope {
        Some(s) => match s.to_ascii_lowercase().as_str() {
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
        },
        None => {
            let has_preflop_only = spec.unopened.is_some() || spec.open_first_in.is_some();
            let has_postflop_only = !spec.board_textures.is_empty()
                || !spec.exclude_board_textures.is_empty()
                || !spec.hand_classes.is_empty()
                || !spec.exclude_hand_classes.is_empty()
                || spec.is_pfa.is_some()
                || spec.aggr_is_pfa.is_some()
                || spec
                    .action_kinds
                    .iter()
                    .any(|k| k.trim().eq_ignore_ascii_case("bet"));
            if has_preflop_only && !has_postflop_only {
                StatScope::Preflop
            } else if has_postflop_only && !has_preflop_only {
                StatScope::Flop
            } else {
                return Err(StatsError::ParseError(
                    "missing required field 'scope' (expected one of: Preflop, Flop, Turn, River, Postflop, Hand, AnyDecision)"
                        .into(),
                ));
            }
        }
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
    if let Some(u) = spec.unopened {
        opp_preds.push(if u { Pred::Unopened } else { Pred::not(Pred::Unopened) });
    }
    if let Some(ofi) = spec.open_first_in {
        opp_preds.push(if ofi {
            Pred::OpenFirstIn
        } else {
            Pred::not(Pred::OpenFirstIn)
        });
    }
    if let Some(ap) = spec.aggr_is_pfa {
        opp_preds.push(if ap {
            Pred::AggrIsPfa
        } else {
            Pred::not(Pred::AggrIsPfa)
        });
    }
    if let Some(ref hprev) = spec.hero_prev_on_street {
        match hprev.trim().to_ascii_lowercase().as_str() {
            "empty" | "none" => opp_preds.push(Pred::HeroPrevOnStreet(HeroPrevMatch::Empty)),
            "check" | "x" => opp_preds.push(Pred::HeroPrevOnStreet(HeroPrevMatch::Check)),
            "has_check" | "hascheck" => {
                opp_preds.push(Pred::HeroPrevOnStreet(HeroPrevMatch::HasCheck))
            }
            "empty_or_check" | "emptyorcheck" | "empty_or_x" => {
                opp_preds.push(Pred::HeroPrevOnStreet(HeroPrevMatch::EmptyOrCheck))
            }
            "has_bet_or_raise" | "hasbetorraise" | "bet_or_raise" | "aggr" => {
                opp_preds.push(Pred::HeroPrevOnStreet(HeroPrevMatch::HasBetOrRaise))
            }
            "has_call" | "hascall" | "call" => {
                opp_preds.push(Pred::HeroPrevOnStreet(HeroPrevMatch::HasCall))
            }
            "non_empty" | "nonempty" | "acted" => {
                opp_preds.push(Pred::HeroPrevOnStreet(HeroPrevMatch::NonEmpty))
            }
            "" | "any" => {}
            other => {
                return Err(StatsError::ParseError(format!(
                    "unknown hero_prev_on_street '{other}'"
                )))
            }
        }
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
    if let Some(rna) = spec.raise_nonallin_available {
        opp_preds.push(if rna {
            Pred::NaiRaiseAvail
        } else {
            Pred::not(Pred::NaiRaiseAvail)
        });
    }
    if let Some(hhc) = spec.has_hole_cards {
        opp_preds.push(if hhc {
            Pred::HasHoleCards
        } else {
            Pred::not(Pred::HasHoleCards)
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

    let bt_mode_any = match spec
        .board_textures_mode
        .as_deref()
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "all" => false,
        "any" => true,
        other => {
            return Err(StatsError::ParseError(format!(
                "unknown board_textures_mode '{other}'"
            )))
        }
    };
    if !spec.board_textures.is_empty() {
        let mut raw_mask = 0u32;
        let mut virtual_specs: Vec<BoardTexSpec> = Vec::new();
        for tex in &spec.board_textures {
            let trimmed = tex.trim();
            if !trimmed.is_empty() {
                match parse_board_texture_spec(trimmed)? {
                    BoardTexSpec::Bit(b) => raw_mask |= b,
                    v => virtual_specs.push(v),
                }
            }
        }
        if bt_mode_any {
            let mut any_parts: Vec<Pred> = Vec::new();
            if raw_mask != 0 {
                any_parts.push(Pred::BoardTextureAny(raw_mask));
            }
            for v in virtual_specs {
                any_parts.push(v.to_pred());
            }
            if any_parts.len() == 1 {
                opp_preds.push(any_parts.pop().unwrap());
            } else if !any_parts.is_empty() {
                opp_preds.push(Pred::or(any_parts));
            }
        } else {
            // Axis-aware default ("all"): multiple tags on a mutually-exclusive axis
            // (`ace_high` + `king_high`, or `rainbow` + `two_tone`) combine with OR within
            // that axis, while separate axes (`monotone` + `ace_high`) stay AND!
            let mut rem = raw_mask;
            let high_bits = rem & FLOP_HIGH_CARD_AXIS;
            if high_bits.count_ones() > 1 {
                opp_preds.push(Pred::BoardTextureAny(high_bits));
                rem &= !FLOP_HIGH_CARD_AXIS;
            }
            let suit_bits = rem & FLOP_SUIT_AXIS;
            if suit_bits.count_ones() > 1 {
                opp_preds.push(Pred::BoardTextureAny(suit_bits));
                rem &= !FLOP_SUIT_AXIS;
            }
            if rem != 0 {
                opp_preds.push(Pred::BoardTextureAll(rem));
            }
            for v in virtual_specs {
                opp_preds.push(v.to_pred());
            }
        }
    }
    if !spec.exclude_board_textures.is_empty() {
        let mut mask = 0u32;
        let mut virtual_excl: Vec<Pred> = Vec::new();
        for tex in &spec.exclude_board_textures {
            let trimmed = tex.trim();
            if !trimmed.is_empty() {
                match parse_board_texture_spec(trimmed)? {
                    BoardTexSpec::Bit(b) => mask |= b,
                    v => virtual_excl.push(Pred::not(v.to_pred())),
                }
            }
        }
        if mask != 0 {
            opp_preds.push(Pred::BoardTextureNone(mask));
        }
        opp_preds.extend(virtual_excl);
    }

    let hc_mode_all = match spec
        .hand_classes_mode
        .as_deref()
        .unwrap_or("any")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "any" => false,
        "all" => true,
        other => {
            return Err(StatsError::ParseError(format!(
                "unknown hand_classes_mode '{other}'"
            )))
        }
    };
    if let Some(p) = compile_hand_class_group(&spec.hand_classes, hc_mode_all)? {
        opp_preds.push(p);
    }
    if let Some(p) = compile_hand_class_group(&spec.exclude_hand_classes, false)? {
        opp_preds.push(Pred::not(p));
    }

    if !spec.combo_ranges.is_empty() {
        let mask = parse_combo_169_ranges(&spec.combo_ranges)?;
        if mask != [0, 0, 0] {
            opp_preds.push(Pred::Combo169In(mask));
        }
    }
    if !spec.exclude_combo_ranges.is_empty() {
        let mask = parse_combo_169_ranges(&spec.exclude_combo_ranges)?;
        if mask != [0, 0, 0] {
            opp_preds.push(Pred::not(Pred::Combo169In(mask)));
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
    let mut all_size_preds = Vec::with_capacity(1 + spec.size_ranges_bp.len());
    if let Some(p) = compile_size_range_pred(
        spec.min_size_bp,
        spec.max_size_bp,
        spec.sizing_basis.as_deref(),
    )? {
        all_size_preds.push(p);
    }
    for r in &spec.size_ranges_bp {
        let basis = r.basis.as_deref().or(spec.sizing_basis.as_deref());
        let p = compile_size_range_pred(r.min_bp, r.max_bp, basis)?.ok_or_else(|| {
            StatsError::ParseError(
                "size_ranges_bp entry requires min_bp or max_bp".to_string(),
            )
        })?;
        all_size_preds.push(p);
    }
    if all_size_preds.len() == 1 {
        act_preds.push(all_size_preds.pop().unwrap());
    } else if all_size_preds.len() >= 2 {
        act_preds.push(Pred::Or(all_size_preds));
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

fn compile_size_range_pred(
    min_bp: Option<i64>,
    max_bp: Option<i64>,
    sizing_basis: Option<&str>,
) -> Result<Option<Pred>> {
    if min_bp.is_none() && max_bp.is_none() {
        return Ok(None);
    }
    if let (Some(lo), Some(hi)) = (min_bp, max_bp) {
        if lo > hi {
            return Err(StatsError::ParseError(format!(
                "invalid sizing range [{lo}, {hi}): min must be <= max"
            )));
        }
    }
    let basis = match sizing_basis {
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
    let mut parts = Vec::with_capacity(2);
    if let Some(lo) = min_bp {
        parts.push(Pred::cmp_field(field, CmpOp::Ge, (lo as f64) / scale));
    }
    if let Some(hi) = max_bp {
        parts.push(Pred::cmp_field(field, CmpOp::Lt, (hi as f64) / scale));
    }
    Ok(Some(if parts.len() == 1 {
        parts.pop().unwrap()
    } else {
        Pred::And(parts)
    }))
}

enum HandClassToken {
    ClassBits(u16),
    CatBit(u8),
    DrawPred(Pred),
}

fn parse_hand_class_token(cls: &str) -> Result<HandClassToken> {
    let token = match cls.trim().to_ascii_lowercase().as_str() {
        "air" => HandClassToken::ClassBits(
            (1 << HandClass::Air as u8)
                | (1 << HandClass::AirOneOver as u8)
                | (1 << HandClass::AirTwoOver as u8),
        ),
        "air_1_over" => HandClassToken::ClassBits(1 << HandClass::AirOneOver as u8),
        "air_2_over" => HandClassToken::ClassBits(1 << HandClass::AirTwoOver as u8),
        "underpair" => HandClassToken::ClassBits(1 << HandClass::Underpair as u8),
        "weak_pair" => HandClassToken::ClassBits(
            (1 << HandClass::Underpair as u8)
                | (1 << HandClass::WeakPair as u8)
                | (1 << HandClass::ThirdPair as u8)
                | (1 << HandClass::SecondPair as u8),
        ),
        "third_pair" => HandClassToken::ClassBits(1 << HandClass::ThirdPair as u8),
        "second_pair" => HandClassToken::ClassBits(1 << HandClass::SecondPair as u8),
        "top_pair" => HandClassToken::ClassBits(
            (1 << HandClass::TopPairWeakKicker as u8)
                | (1 << HandClass::TopPairStrongKicker as u8),
        ),
        "top_pair_weak" => HandClassToken::ClassBits(1 << HandClass::TopPairWeakKicker as u8),
        "top_pair_strong" => HandClassToken::ClassBits(1 << HandClass::TopPairStrongKicker as u8),
        "overpair" => HandClassToken::ClassBits(1 << HandClass::Overpair as u8),
        "two_pair" => HandClassToken::ClassBits(1 << HandClass::TwoPair as u8),
        "trips" => HandClassToken::ClassBits(1 << HandClass::Trips as u8),
        "set" | "set_or_trips" => HandClassToken::ClassBits(
            (1 << HandClass::Trips as u8) | (1 << HandClass::Set as u8),
        ),
        "straight" => HandClassToken::ClassBits(1 << HandClass::Straight as u8),
        "flush" => HandClassToken::ClassBits(1 << HandClass::Flush as u8),
        "full_house" | "quads" | "full_house_plus" => {
            HandClassToken::ClassBits(1 << HandClass::FullHousePlus as u8)
        }
        "flush_draw" | "fd" => HandClassToken::DrawPred(Pred::HasFlushDraw),
        "oesd" => HandClassToken::DrawPred(Pred::HasOesd),
        "gutshot" => HandClassToken::DrawPred(Pred::HasGutshot),
        "draw" => HandClassToken::CatBit(1 << (PostflopCategory::Draw as u8)),
        "weak" => HandClassToken::CatBit(1 << (PostflopCategory::Weak as u8)),
        "medium" => HandClassToken::CatBit(1 << (PostflopCategory::Medium as u8)),
        "strong" => HandClassToken::CatBit(1 << (PostflopCategory::Strong as u8)),
        "monster" => HandClassToken::CatBit(1 << (PostflopCategory::Monster as u8)),
        other => {
            return Err(StatsError::ParseError(format!(
                "unknown hand_class '{other}'"
            )))
        }
    };
    Ok(token)
}

fn compile_hand_class_group(classes: &[String], mode_all: bool) -> Result<Option<Pred>> {
    if classes.is_empty() {
        return Ok(None);
    }
    if mode_all {
        let mut and_parts = Vec::new();
        for cls in classes {
            if cls.trim().is_empty() {
                continue;
            }
            match parse_hand_class_token(cls)? {
                HandClassToken::ClassBits(b) => and_parts.push(Pred::HandClassIn(b)),
                HandClassToken::CatBit(c) => and_parts.push(Pred::PostflopCategoryIn(c)),
                HandClassToken::DrawPred(p) => and_parts.push(p),
            }
        }
        return Ok(match and_parts.len() {
            0 => None,
            1 => Some(and_parts.pop().unwrap()),
            _ => Some(Pred::And(and_parts)),
        });
    }
    let mut class_mask = 0u16;
    let mut cat_mask = 0u8;
    let mut draw_preds: Vec<Pred> = Vec::new();
    for cls in classes {
        if cls.trim().is_empty() {
            continue;
        }
        match parse_hand_class_token(cls)? {
            HandClassToken::ClassBits(b) => class_mask |= b,
            HandClassToken::CatBit(c) => cat_mask |= c,
            HandClassToken::DrawPred(p) => draw_preds.push(p),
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
    Ok(match or_parts.len() {
        0 => None,
        1 => Some(or_parts.pop().unwrap()),
        _ => Some(Pred::Or(or_parts)),
    })
}

fn parse_rank_idx(c: u8) -> Option<usize> {
    match c.to_ascii_uppercase() {
        b'A' => Some(0),
        b'K' => Some(1),
        b'Q' => Some(2),
        b'J' => Some(3),
        b'T' => Some(4),
        b'9' => Some(5),
        b'8' => Some(6),
        b'7' => Some(7),
        b'6' => Some(8),
        b'5' => Some(9),
        b'4' => Some(10),
        b'3' => Some(11),
        b'2' => Some(12),
        _ => None,
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum ComboSuitKind {
    Pair,
    Suited,
    Offsuit,
    Both,
}

fn parse_combo_atom(tok: &str) -> Option<(usize, usize, ComboSuitKind)> {
    let b = tok.as_bytes();
    match b.len() {
        2 => {
            let r1 = parse_rank_idx(b[0])?;
            let r2 = parse_rank_idx(b[1])?;
            if r1 == r2 {
                Some((r1, r1, ComboSuitKind::Pair))
            } else {
                Some((r1.min(r2), r1.max(r2), ComboSuitKind::Both))
            }
        }
        3 => {
            let r1 = parse_rank_idx(b[0])?;
            let r2 = parse_rank_idx(b[1])?;
            if r1 == r2 {
                return None;
            }
            let kind = match b[2].to_ascii_lowercase() {
                b's' => ComboSuitKind::Suited,
                b'o' => ComboSuitKind::Offsuit,
                _ => return None,
            };
            Some((r1.min(r2), r1.max(r2), kind))
        }
        _ => None,
    }
}

#[inline]
fn set_combo_169_bit(mask: &mut [u64; 3], r1: usize, r2: usize, suited: bool) {
    let hi = r1.min(r2);
    let lo = r1.max(r2);
    let idx = if hi == lo {
        hi * 13 + hi
    } else if suited {
        hi * 13 + lo
    } else {
        lo * 13 + hi
    };
    mask[idx / 64] |= 1u64 << (idx % 64);
}

#[inline]
fn set_combo_atom(mask: &mut [u64; 3], r1: usize, r2: usize, kind: ComboSuitKind) {
    match kind {
        ComboSuitKind::Pair => set_combo_169_bit(mask, r1, r1, false),
        ComboSuitKind::Suited => set_combo_169_bit(mask, r1, r2, true),
        ComboSuitKind::Offsuit => set_combo_169_bit(mask, r1, r2, false),
        ComboSuitKind::Both => {
            set_combo_169_bit(mask, r1, r2, true);
            set_combo_169_bit(mask, r1, r2, false);
        }
    }
}

/// Parse NLH 169-combo range strings (`"AA,KK"`, `"ATs+"`, `"77-JJ"`, `"A2s-A5s"`, `"T9s-65s"`)
/// into the 169-bit mask expected by [`Pred::Combo169In`].
pub fn parse_combo_169_ranges(specs: &[String]) -> Result<[u64; 3]> {
    let mut mask = [0u64; 3];
    for entry in specs {
        for raw_tok in entry.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
            let tok = raw_tok.trim();
            if tok.is_empty() {
                continue;
            }
            if let Some(base) = tok.strip_suffix('+') {
                let Some((hi, lo, kind)) = parse_combo_atom(base) else {
                    return Err(StatsError::ParseError(format!(
                        "invalid combo_range token '{tok}'"
                    )));
                };
                match kind {
                    ComboSuitKind::Pair => {
                        for r in 0..=hi {
                            set_combo_169_bit(&mut mask, r, r, false);
                        }
                    }
                    ComboSuitKind::Suited | ComboSuitKind::Offsuit | ComboSuitKind::Both => {
                        for k in (hi + 1)..=lo {
                            set_combo_atom(&mut mask, hi, k, kind);
                        }
                    }
                }
            } else if let Some((lhs, rhs)) = tok.split_once('-') {
                let (Some((l_hi, l_lo, l_kind)), Some((r_hi, r_lo, r_kind))) =
                    (parse_combo_atom(lhs.trim()), parse_combo_atom(rhs.trim()))
                else {
                    return Err(StatsError::ParseError(format!(
                        "invalid combo_range dash span '{tok}'"
                    )));
                };
                if l_kind != r_kind {
                    return Err(StatsError::ParseError(format!(
                        "mismatched suitedness in combo_range '{tok}'"
                    )));
                }
                match l_kind {
                    ComboSuitKind::Pair => {
                        let start = l_hi.min(r_hi);
                        let end = l_hi.max(r_hi);
                        for r in start..=end {
                            set_combo_169_bit(&mut mask, r, r, false);
                        }
                    }
                    ComboSuitKind::Suited | ComboSuitKind::Offsuit | ComboSuitKind::Both => {
                        if l_hi == r_hi {
                            let start_k = l_lo.min(r_lo);
                            let end_k = l_lo.max(r_lo);
                            for k in start_k..=end_k {
                                set_combo_atom(&mut mask, l_hi, k, l_kind);
                            }
                        } else if (l_lo - l_hi) == (r_lo - r_hi) {
                            let gap = l_lo - l_hi;
                            let start_h = l_hi.min(r_hi);
                            let end_h = l_hi.max(r_hi);
                            for h in start_h..=end_h {
                                set_combo_atom(&mut mask, h, h + gap, l_kind);
                            }
                        } else {
                            return Err(StatsError::ParseError(format!(
                                "invalid combo_range span '{tok}': expected same top rank or constant gap"
                            )));
                        }
                    }
                }
            } else {
                let Some((hi, lo, kind)) = parse_combo_atom(tok) else {
                    return Err(StatsError::ParseError(format!(
                        "invalid combo_range token '{tok}'"
                    )));
                };
                set_combo_atom(&mut mask, hi, lo, kind);
            }
        }
    }
    Ok(mask)
}

fn normalize_custom_group(group: &str) -> String {
    let trimmed = group.trim();
    if trimmed.is_empty() {
        "Custom".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Compile a single stored custom stat JSON spec into `reg` using `group` (defaults to `"Custom"`).
pub fn compile_custom_stat_spec_into_registry_with_group(
    reg: &mut StatRegistry,
    stat_id: &str,
    group: &str,
    spec_json: &str,
) -> Result<()> {
    let spec: CustomStatStoredSpec = serde_json::from_str(spec_json)
        .map_err(|e| StatsError::ParseError(format!("invalid custom stat JSON for '{stat_id}': {e}")))?;
    let norm_group = normalize_custom_group(group);
    match spec.kind.trim().to_ascii_lowercase().as_str() {
        "expression" | "expr" => {
            let espec = spec.expression.ok_or_else(|| {
                StatsError::ParseError("expression payload required for kind='expression'".into())
            })?;
            let mut def = ExpressionStatDef::parse(stat_id, &espec.formula)?;
            def.group = norm_group;
            reg.register_expression(def);
        }
        "plain" => {
            let mut pspec = spec.plain.ok_or_else(|| {
                StatsError::ParseError("plain payload required for kind='plain'".into())
            })?;
            pspec.id = Some(stat_id.to_string());
            let mut def = build_plain_stat_from_spec(&pspec)?;
            def.group = norm_group;
            reg.register_plain(def);
        }
        other => {
            return Err(StatsError::ParseError(format!(
                "unknown custom stat kind '{other}' (expected 'plain' or 'expression')"
            )));
        }
    }
    Ok(())
}

/// Compile a single stored custom stat JSON spec into `reg`.
pub fn compile_custom_stat_spec_into_registry(
    reg: &mut StatRegistry,
    stat_id: &str,
    spec_json: &str,
) -> Result<()> {
    compile_custom_stat_spec_into_registry_with_group(reg, stat_id, "Custom", spec_json)
}

/// Compile a batch of custom stats in two passes (plain stats first, then expression stats)
/// preserving each stat's stored `group` (empty falls back to `"Custom"`).
pub fn compile_custom_stats_two_pass_with_groups<'a>(
    reg: &mut StatRegistry,
    specs: &[(&'a str, &'a str, &'a str)],
) {
    let mut exprs: Vec<(&'a str, &'a str, CustomStatStoredSpec)> = Vec::new();
    for &(stat_id, group, spec_json) in specs {
        let Ok(spec) = serde_json::from_str::<CustomStatStoredSpec>(spec_json) else {
            continue;
        };
        let norm_group = normalize_custom_group(group);
        match spec.kind.trim().to_ascii_lowercase().as_str() {
            "expression" | "expr" => {
                exprs.push((stat_id, group, spec));
            }
            "plain" => {
                if let Some(mut pspec) = spec.plain {
                    pspec.id = Some(stat_id.to_string());
                    if let Ok(mut def) = build_plain_stat_from_spec(&pspec) {
                        def.group = norm_group;
                        reg.register_plain(def);
                    }
                }
            }
            _ => {}
        }
    }
    for (stat_id, group, spec) in exprs {
        if let Some(espec) = spec.expression {
            if let Ok(mut def) = ExpressionStatDef::parse(stat_id, &espec.formula) {
                def.group = normalize_custom_group(group);
                reg.register_expression(def);
            }
        }
    }
}

/// Compile a batch of custom stats in two passes (plain stats first, then expression stats)
/// so expression stats referencing custom plain stats resolve regardless of ordering.
pub fn compile_custom_stats_two_pass<'a>(
    reg: &mut StatRegistry,
    specs: &[(&'a str, &'a str)],
) {
    let with_groups: Vec<(&'a str, &'a str, &'a str)> = specs
        .iter()
        .map(|&(id, json)| (id, "Custom", json))
        .collect();
    compile_custom_stats_two_pass_with_groups(reg, &with_groups);
}
