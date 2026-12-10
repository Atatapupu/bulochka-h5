use crate::query::QueryFilter;
use crate::vm::{
    pos_bit, ActionMask, CmpOp, ExpressionStatDef, HeroPrevMatch, LineAnchor, LinePattern,
    NumericField, PlainStatDef, Pred, StatDef, StatRegistry, StatScope, StreetLineMatch,
    StreetRole, BLINDS_POS_MASK, STEAL_POS_MASK,
};
use pd_model::{GameFormat, Position, Street};
use serde::{Deserialize, Serialize};

fn line_suffix(spec: &str) -> Pred {
    Pred::LineMatch(
        LinePattern::parse_dsl(spec, None, LineAnchor::Suffix)
            .expect("built-in suffix line DSL must be valid"),
    )
}

fn line_subseq(spec: &str) -> Pred {
    Pred::LineMatch(
        LinePattern::parse_dsl(spec, None, LineAnchor::Subsequence)
            .expect("built-in subsequence line DSL must be valid"),
    )
}

fn line_on(street: Street, spec: &str, anchor: LineAnchor) -> Pred {
    Pred::LineMatch(
        LinePattern::parse_dsl(spec, Some(street), anchor)
            .expect("built-in street line DSL must be valid"),
    )
}

fn cmp_eq(field: NumericField, val: f64) -> Pred {
    Pred::cmp_field(field, CmpOp::Eq, val)
}

fn cmp_ge(field: NumericField, val: f64) -> Pred {
    Pred::cmp_field(field, CmpOp::Ge, val)
}

fn cmp_gt(field: NumericField, val: f64) -> Pred {
    Pred::cmp_field(field, CmpOp::Gt, val)
}

/// Shared canonical predicate building blocks used by both [`canonical_pack`] and [`portrait_cubes_pack`]
/// so preflop/postflop poker rules stay 100% consistent across catalogs, HUDs, and AntiFraud vectors.
struct BuiltinPreds {
    act_raise: Pred,
    act_call: Pred,
    act_fold: Pred,
    act_bet: Pred,
    act_check: Pred,
    limp_opp: Pred,
    threebet_opp: Pred,
    threebet_nai_opp: Pred,
    squeeze_opp: Pred,
    vs_open_first_opp: Pred,
    vs_3bet_opp: Pred,
    vs_4bet_opp: Pred,
    iso_raise_opp: Pred,
    cold_call_opp: Pred,
    first_to_bet: Pred,
    facing_bet: Pred,
    facing_raise: Pred,
    opp_checked_before: Pred,
    cbet_flop_opp: Pred,
    cbet_turn_opp: Pred,
    cbet_river_opp: Pred,
    delayed_cbet_opp: Pred,
    vs_cbet_flop: Pred,
    vs_cbet_turn: Pred,
    vs_cbet_river: Pred,
    donk_flop_opp: Pred,
    donk_turn_opp: Pred,
    donk_river_opp: Pred,
    bet_vs_missed_cbet_flop_opp: Pred,
    bet_vs_dbl_missed_cbet_opp: Pred,
    probe_turn_opp: Pred,
    probe_river_opp: Pred,
    float_turn_opp: Pred,
    float_river_opp: Pred,
    check_raise_opp: Pred,
}

impl BuiltinPreds {
    fn new() -> Self {
        let act_raise = Pred::ActionIs(ActionMask::BET_OR_RAISE);
        let act_call = Pred::ActionIs(ActionMask::CALL);
        let act_fold = Pred::ActionIs(ActionMask::FOLD);
        let act_bet = Pred::ActionIs(ActionMask::BET);
        let act_check = Pred::ActionIs(ActionMask::CHECK);

        // Straddle-safe pre-decision limp opportunity: must face chips to call (>0 bb, excludes free BB/straddle check)
        // and calling must not put Hero all-in.
        let limp_opp = Pred::and(vec![
            Pred::not(Pred::HeroActedBeforeOnStreet),
            Pred::NoRaiseBeforeOnStreet,
            cmp_gt(NumericField::ToCallBb, 0.0),
            Pred::not(Pred::CallIsAllIn),
        ]);

        let threebet_opp = Pred::and(vec![
            cmp_eq(NumericField::NBets, 1.0),
            cmp_eq(NumericField::NShortAllins, 0.0),
            Pred::HeroPrevOnStreet(HeroPrevMatch::EmptyOrCheck),
            Pred::RaiseAvail,
        ]);
        let threebet_nai_opp = Pred::and(vec![
            cmp_eq(NumericField::NBets, 1.0),
            cmp_eq(NumericField::NShortAllins, 0.0),
            Pred::HeroPrevOnStreet(HeroPrevMatch::EmptyOrCheck),
            Pred::NaiRaiseAvail,
        ]);
        // Must require NShortAllins == 0 so Open + incomplete short all-in (0 real callers) is not a squeeze.
        let squeeze_opp = Pred::and(vec![
            cmp_eq(NumericField::NBets, 1.0),
            cmp_ge(NumericField::NCallers, 1.0),
            cmp_eq(NumericField::NShortAllins, 0.0),
            Pred::HeroPrevOnStreet(HeroPrevMatch::EmptyOrCheck),
            Pred::RaiseAvail,
        ]);
        let iso_raise_opp = Pred::and(vec![
            Pred::not(Pred::HeroActedBeforeOnStreet),
            Pred::NoRaiseBeforeOnStreet,
            cmp_ge(NumericField::NCallers, 1.0),
            Pred::RaiseAvail,
        ]);
        // Non-blind cold call facing a single open raise without calling an all-in.
        let cold_call_opp = Pred::and(vec![
            cmp_eq(NumericField::NBets, 1.0),
            cmp_eq(NumericField::NShortAllins, 0.0),
            Pred::not(Pred::HeroActedBeforeOnStreet),
            Pred::not(Pred::HeroPosIn(BLINDS_POS_MASK)),
            Pred::not(Pred::FacingAllIn),
            Pred::not(Pred::CallIsAllIn),
        ]);
        let vs_open_first_opp = Pred::and(vec![
            cmp_eq(NumericField::NBets, 1.0),
            cmp_eq(NumericField::NCallers, 0.0),
            cmp_eq(NumericField::NShortAllins, 0.0),
            Pred::OpenFirstIn,
            Pred::not(Pred::HeroActedBeforeOnStreet),
        ]);
        let vs_3bet_opp = Pred::and(vec![
            cmp_eq(NumericField::NBets, 2.0),
            cmp_eq(NumericField::HeroPreflopRaiseLevel, 1.0),
        ]);
        let vs_4bet_opp = Pred::and(vec![
            cmp_eq(NumericField::NBets, 3.0),
            cmp_eq(NumericField::HeroPreflopRaiseLevel, 2.0),
            cmp_eq(NumericField::ActionNumOnStreet, 1.0),
            Pred::HeroPrevOnStreet(HeroPrevMatch::HasBetOrRaise),
        ]);

        // Require `ToCallBb == 0` and `NShortAllins == 0` so postflop incomplete short all-ins `< 1 bb`
        // never create false first-to-bet or opp-checked-before opportunities.
        let first_to_bet = Pred::and(vec![
            cmp_eq(NumericField::NBets, 0.0),
            cmp_eq(NumericField::ToCallBb, 0.0),
            cmp_eq(NumericField::NShortAllins, 0.0),
            cmp_eq(NumericField::ActionNumOnStreet, 0.0),
        ]);
        let facing_bet = Pred::and(vec![
            cmp_eq(NumericField::NBets, 1.0),
            Pred::HeroPrevOnStreet(HeroPrevMatch::EmptyOrCheck),
        ]);
        let facing_raise = Pred::or(vec![
            Pred::and(vec![
                cmp_ge(NumericField::NBets, 2.0),
                cmp_eq(NumericField::ActionNumOnStreet, 1.0),
                Pred::HeroPrevOnStreet(HeroPrevMatch::HasBetOrRaise),
            ]),
            Pred::and(vec![
                cmp_ge(NumericField::NBets, 3.0),
                cmp_eq(NumericField::ActionNumOnStreet, 2.0),
                Pred::HeroPrevOnStreet(HeroPrevMatch::HasCheck),
                Pred::HeroPrevOnStreet(HeroPrevMatch::HasBetOrRaise),
                Pred::not(Pred::HeroPrevOnStreet(HeroPrevMatch::HasCall)),
            ]),
        ]);
        let opp_checked_before = Pred::and(vec![
            cmp_eq(NumericField::NBets, 0.0),
            cmp_eq(NumericField::ToCallBb, 0.0),
            cmp_eq(NumericField::NShortAllins, 0.0),
            cmp_ge(NumericField::NChecked, 1.0),
            cmp_eq(NumericField::ActionNumOnStreet, 0.0),
        ]);

        let cbet_flop_opp = Pred::and(vec![Pred::IsPfa, first_to_bet.clone()]);
        let cbet_turn_opp = Pred::and(vec![
            Pred::IsPfa,
            Pred::HeroStreetLine {
                street: Street::Flop,
                line: StreetLineMatch::SingleBet,
            },
            first_to_bet.clone(),
        ]);
        let cbet_river_opp = Pred::and(vec![
            Pred::IsPfa,
            Pred::HeroStreetLine {
                street: Street::Flop,
                line: StreetLineMatch::SingleBet,
            },
            Pred::HeroStreetLine {
                street: Street::Turn,
                line: StreetLineMatch::SingleBet,
            },
            first_to_bet.clone(),
        ]);
        let delayed_cbet_opp = Pred::and(vec![
            Pred::IsPfa,
            Pred::FirstBettorRole {
                street: Street::Flop,
                role: StreetRole::None,
            },
            first_to_bet.clone(),
        ]);

        let vs_cbet_flop = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::AggrIsPfa,
            facing_bet.clone(),
        ]);
        let vs_cbet_turn = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::FirstBettorRole {
                street: Street::Flop,
                role: StreetRole::Pfa,
            },
            cmp_eq(NumericField::NbFlop, 1.0),
            Pred::HeroStreetLine {
                street: Street::Flop,
                line: StreetLineMatch::CallOrCheckCall,
            },
            Pred::AggrIsPfa,
            facing_bet.clone(),
        ]);
        let vs_cbet_river = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::FirstBettorRole {
                street: Street::Flop,
                role: StreetRole::Pfa,
            },
            cmp_eq(NumericField::NbFlop, 1.0),
            Pred::HeroStreetLine {
                street: Street::Flop,
                line: StreetLineMatch::CallOrCheckCall,
            },
            Pred::FirstBettorRole {
                street: Street::Turn,
                role: StreetRole::Pfa,
            },
            cmp_eq(NumericField::NbTurn, 1.0),
            Pred::HeroStreetLine {
                street: Street::Turn,
                line: StreetLineMatch::CallOrCheckCall,
            },
            Pred::AggrIsPfa,
            facing_bet.clone(),
        ]);

        let donk_flop_opp = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::PfaIn,
            Pred::not(Pred::PfaAllIn),
            Pred::not(Pred::PfaBefore),
            first_to_bet.clone(),
        ]);
        // Require single bet on prior street (`NbFlop == 1` / `NbTurn == 1`) so Hero's continuation
        // lead after check-raising the prior street is never misclassified as a Donk Bet.
        let donk_turn_opp = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::PfaIn,
            Pred::not(Pred::PfaAllIn),
            Pred::not(Pred::PfaBefore),
            Pred::FirstBettorRole {
                street: Street::Flop,
                role: StreetRole::Pfa,
            },
            cmp_eq(NumericField::NbFlop, 1.0),
            first_to_bet.clone(),
        ]);
        let donk_river_opp = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::PfaIn,
            Pred::not(Pred::PfaAllIn),
            Pred::not(Pred::PfaBefore),
            Pred::FirstBettorRole {
                street: Street::Turn,
                role: StreetRole::Pfa,
            },
            cmp_eq(NumericField::NbTurn, 1.0),
            first_to_bet.clone(),
        ]);

        let bet_vs_missed_cbet_flop_opp = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::PfaBefore,
            first_to_bet.clone(),
        ]);
        let bet_vs_dbl_missed_cbet_opp = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::FirstBettorRole {
                street: Street::Flop,
                role: StreetRole::None,
            },
            Pred::PfaBefore,
            first_to_bet.clone(),
        ]);
        let probe_turn_opp = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::PfaIn,
            Pred::not(Pred::PfaAllIn),
            Pred::FirstBettorRole {
                street: Street::Flop,
                role: StreetRole::None,
            },
            Pred::not(Pred::PfaBefore),
            first_to_bet.clone(),
        ]);
        // R24 school canon: Probe River is an OOP lead into PFA's missed Turn barrel after PFA
        // c-bet Flop unraised and Hero called (excludes Hero flop donk/XR and excludes XXB).
        let probe_river_opp = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::PfaIn,
            Pred::not(Pred::PfaAllIn),
            Pred::not(Pred::PfaBefore),
            Pred::FirstBettorRole {
                street: Street::Flop,
                role: StreetRole::Pfa,
            },
            cmp_eq(NumericField::NbFlop, 1.0),
            Pred::HeroStreetLine {
                street: Street::Flop,
                line: StreetLineMatch::CallOrCheckCall,
            },
            Pred::FirstBettorRole {
                street: Street::Turn,
                role: StreetRole::None,
            },
            first_to_bet.clone(),
        ]);
        // R24 school canon: Float Turn / River are the exact IP mirrors of Probe Turn / River.
        let float_turn_opp = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::PfaIn,
            Pred::not(Pred::PfaAllIn),
            Pred::PfaBefore,
            Pred::FirstBettorRole {
                street: Street::Flop,
                role: StreetRole::Pfa,
            },
            cmp_eq(NumericField::NbFlop, 1.0),
            Pred::HeroStreetLine {
                street: Street::Flop,
                line: StreetLineMatch::CallOrCheckCall,
            },
            first_to_bet.clone(),
        ]);
        let float_river_opp = Pred::and(vec![
            Pred::not(Pred::IsPfa),
            Pred::PfaIn,
            Pred::not(Pred::PfaAllIn),
            Pred::PfaBefore,
            Pred::FirstBettorRole {
                street: Street::Turn,
                role: StreetRole::Pfa,
            },
            cmp_eq(NumericField::NbTurn, 1.0),
            Pred::HeroStreetLine {
                street: Street::Turn,
                line: StreetLineMatch::CallOrCheckCall,
            },
            first_to_bet.clone(),
        ]);
        let check_raise_opp = Pred::and(vec![
            Pred::HeroPrevOnStreet(HeroPrevMatch::Check),
            cmp_eq(NumericField::NBets, 1.0),
            Pred::RaiseAvail,
        ]);

        Self {
            act_raise,
            act_call,
            act_fold,
            act_bet,
            act_check,
            limp_opp,
            threebet_opp,
            threebet_nai_opp,
            squeeze_opp,
            iso_raise_opp,
            cold_call_opp,
            vs_open_first_opp,
            vs_3bet_opp,
            vs_4bet_opp,
            first_to_bet,
            facing_bet,
            facing_raise,
            opp_checked_before,
            cbet_flop_opp,
            cbet_turn_opp,
            cbet_river_opp,
            delayed_cbet_opp,
            vs_cbet_flop,
            vs_cbet_turn,
            vs_cbet_river,
            donk_flop_opp,
            donk_turn_opp,
            donk_river_opp,
            bet_vs_missed_cbet_flop_opp,
            bet_vs_dbl_missed_cbet_opp,
            probe_turn_opp,
            probe_river_opp,
            float_turn_opp,
            float_river_opp,
            check_raise_opp,
        }
    }
}

/// Clean 53 built-in core stats exposed in the public catalog, Starter Demo/Spin, and Research Compare.
/// Uses the canonical cut-from-left scale (`EP`..`BB`) with 2-max (`HU`) isolated into `RFI_HU`,
/// plus 4 canonical Spin/short-stack preflop stats (`OPEN_SHOVE`, `LIMP_FOLD`, `LIMP_CALL`, `LIMP_RAISE`).
pub const CORE_BUILTIN_STAT_IDS: &[&str] = &[
    // Overview, Winrate, Showdown & Aggression (9)
    "HANDS",
    "VPIP",
    "PFR",
    "BB_PER_100",
    "EV_BB_PER_100",
    "WWSF",
    "WTSD",
    "WSD",
    "AFQ",
    // RFI non-overlapping cut-from-left EP..SB + HU (11)
    "RFI",
    "RFI_EP_10M",
    "RFI_EP1",
    "RFI_EP2",
    "RFI_MP",
    "RFI_LJ",
    "RFI_HJ",
    "RFI_CO",
    "RFI_BTN",
    "RFI_SB",
    "RFI_HU",
    // Preflop Spots & Blind Defense (14)
    "LIMP",
    "ISO_RAISE",
    "COLD_CALL",
    "THREEBET",
    "SQUEEZE",
    "FOLD_TO_3BET",
    "CALL_3BET",
    "FOURBET",
    "BB_FOLD_VS_OPEN",
    "BB_CALL_VS_OPEN",
    "BB_3BET_VS_OPEN",
    "SB_FOLD_VS_OPEN",
    "SB_CALL_VS_OPEN",
    "SB_3BET_VS_OPEN",
    // Spin & Short-Stack Preflop (4)
    "OPEN_SHOVE",
    "LIMP_FOLD",
    "LIMP_CALL",
    "LIMP_RAISE",
    // Postflop Lines (15)
    "CBET_FLOP",
    "CBET_TURN",
    "CBET_RIVER",
    "DELAYED_CBET_TURN",
    "FOLD_TO_CBET_FLOP",
    "CALL_CBET_FLOP",
    "RAISE_CBET_FLOP",
    "FOLD_TO_CBET_TURN",
    "FOLD_TO_CBET_RIVER",
    "DONK_FLOP",
    "PROBE_TURN",
    "PROBE_RIVER",
    "FLOAT_TURN",
    "FLOAT_RIVER",
    "CHECK_RAISE_FLOP",
];

pub fn is_core_builtin_stat_id(id: &str) -> bool {
    CORE_BUILTIN_STAT_IDS
        .iter()
        .any(|core| id.eq_ignore_ascii_case(core))
}

/// Internal legacy regression pack — NOT exposed as public built-in catalog.
/// Call [`core_builtin_pack`] for the minimal 17 public built-in stats.
pub fn canonical_pack() -> StatRegistry {
    let p = BuiltinPreds::new();
    let mut reg = StatRegistry::new();

    // =========================================================================
    // 1. Hand Scope (12 exact hh888 stats + EV & Cash/MTT/PKO variants)
    // =========================================================================
    reg.register_plain(
        PlainStatDef::count(
            "HANDS",
            StatScope::Hand,
            Pred::True,
            "Hands in which the player was dealt cards.",
        )
        .with_group("Hand"),
    );
    reg.register_plain(
        PlainStatDef::count(
            "HANDS_NO_WALK",
            StatScope::Hand,
            Pred::not(Pred::Walk),
            "Dealt hands without walks (everyone folded to the player in the big blind).",
        )
        .with_group("Hand"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "VPIP",
            StatScope::Hand,
            Pred::ActedPre,
            Pred::Vpip,
            "Voluntarily put chips in preflop (call or raise), of hands with a preflop decision.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "PFR",
            StatScope::Hand,
            Pred::ActedPre,
            Pred::Pfr,
            "Raised preflop at least once. Same denominator as VPIP.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "VPIP_H2N",
            StatScope::Hand,
            Pred::ActedPre,
            Pred::VpipH2n,
            "VPIP as Hand2Note counts it (includes check by a player who posted a blind outside blind seats).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "WTSD",
            StatScope::Hand,
            Pred::ActedFlop,
            Pred::Wtsd,
            "Went to showdown, of hands where the player made a decision on the flop.",
        )
        .with_group("Showdown"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "WTSD_ALL_FLOPS",
            StatScope::Hand,
            Pred::SawFlop,
            Pred::Wtsd,
            "Went to showdown, of all hands that saw a flop, preflop all-ins included.",
        )
        .with_group("Showdown"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "WSD",
            StatScope::Hand,
            Pred::and(vec![Pred::ActedFlop, Pred::Wtsd]),
            Pred::WonAtSd,
            "Won any pot (incl. raked splits and side pots) at showdown, of WTSD showdowns.",
        )
        .with_group("Showdown"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "WSD_ALL",
            StatScope::Hand,
            Pred::WentToSd,
            Pred::WonAtSd,
            "Won any pot (incl. raked splits and side pots), of all showdowns, preflop all-ins included.",
        )
        .with_group("Showdown"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "WWSF",
            StatScope::Hand,
            Pred::ActedFlop,
            Pred::WonAnyPot,
            "Won any pot (incl. raked splits and side pots), of hands where the player made a decision on the flop.",
        )
        .with_group("Showdown"),
    );
    reg.register_plain(
        PlainStatDef::mean(
            "BB_PER_100",
            StatScope::Hand,
            Pred::True,
            NumericField::NetBb,
            100.0,
            "Net winrate in big blinds per 100 dealt hands (after rake).",
        )
        .with_group("Winrate"),
    );
    reg.register_plain(
        PlainStatDef::mean(
            "BB_PER_100_NO_WALK",
            StatScope::Hand,
            Pred::not(Pred::Walk),
            NumericField::NetBb,
            100.0,
            "Net winrate in big blinds per 100 hands without BB walks.",
        )
        .with_group("Winrate"),
    );
    reg.register_plain(
        PlainStatDef::mean(
            "EV_BB_PER_100",
            StatScope::Hand,
            Pred::True,
            NumericField::EvNetBb,
            100.0,
            "All-in adjusted EV winrate in big blinds per 100 dealt hands.",
        )
        .with_group("Winrate"),
    );
    reg.register_plain(
        PlainStatDef::mean(
            "EV_BB_PER_100_NO_WALK",
            StatScope::Hand,
            Pred::not(Pred::Walk),
            NumericField::EvNetBb,
            100.0,
            "All-in adjusted EV winrate in big blinds per 100 hands without BB walks.",
        )
        .with_group("Winrate"),
    );
    reg.register_plain(
        PlainStatDef::mean(
            "CASH_BB_PER_100",
            StatScope::Hand,
            Pred::IsCash,
            NumericField::NetBb,
            100.0,
            "Cash game net winrate bb/100.",
        )
        .with_group("Winrate"),
    );
    reg.register_plain(
        PlainStatDef::mean(
            "MTT_BB_PER_100",
            StatScope::Hand,
            Pred::IsTournament,
            NumericField::NetBb,
            100.0,
            "Tournament (MTT/PKO/SNG/BLAST) chip winrate bb/100.",
        )
        .with_group("Winrate"),
    );
    reg.register_plain(
        PlainStatDef::mean(
            "PKO_BB_PER_100",
            StatScope::Hand,
            Pred::IsPko,
            NumericField::NetBb,
            100.0,
            "PKO / Mystery Bounty chip winrate bb/100.",
        )
        .with_group("Winrate"),
    );

    // =========================================================================
    // 2. Preflop (all exact hh888 preflop stats + sibling closure stats)
    // =========================================================================
    let act_raise = &p.act_raise;
    let act_call = &p.act_call;
    let act_fold = &p.act_fold;
    let act_bet = &p.act_bet;

    let rfi_opp = Pred::and(vec![
        Pred::not(Pred::HeroPosIn(pos_bit(Position::Bb))),
        Pred::Unopened,
        cmp_gt(NumericField::ToCallBb, 0.0),
        Pred::RaiseAvail,
    ]);
    reg.register_plain(
        PlainStatDef::freq(
            "RFI",
            StatScope::Preflop,
            rfi_opp.clone(),
            act_raise.clone(),
            "Raise first in: everyone before folded, Hero (non-BB) faces >=0.5bb to call and has chips for a raise (partitions into 3..9m RFI + RFI_HU).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "OPEN_SHOVE",
            StatScope::Preflop,
            rfi_opp,
            Pred::and(vec![act_raise.clone(), Pred::IsModeAllIn]),
            "Unopened pot (first to enter), shoves all-in (works in 3-max, HU and full-ring; respects All-In mode).",
        )
        .with_group("Preflop"),
    );

    for (suffix, pos, desc) in [
        ("EP_10M", Position::Ep, "RFI from EP (10-max seat 1; 3..10-max tables only)."),
        ("EP1", Position::Utg, "RFI from EP1 (9-max seat 1 / 10-max seat 2; 3..10-max tables only)."),
        ("EP2", Position::Utg1, "RFI from EP2 (8-max first seat / 9-max seat 2; 3..10-max tables only)."),
        ("MP", Position::Utg2, "RFI from MP (7-max first seat / 8-max seat 2 / 9-max seat 3; 3..10-max tables only)."),
        ("LJ", Position::Lj, "RFI from LJ (6-max first seat / 7..10-max LJ; 3..10-max tables only)."),
        ("HJ", Position::Hj, "RFI from HJ (3..10-max tables only)."),
        ("CO", Position::Co, "RFI from CO (3..10-max tables only)."),
        ("BTN", Position::Btn, "RFI from BTN (3..10-max tables only)."),
        ("SB", Position::Sb, "RFI from SB (3..10-max tables only; excludes 2-max HU)."),
    ] {
        reg.register_plain(
            PlainStatDef::freq(
                format!("RFI_{suffix}"),
                StatScope::Preflop,
                Pred::and(vec![
                    Pred::not(Pred::IsHuTable),
                    Pred::Unopened,
                    cmp_gt(NumericField::ToCallBb, 0.0),
                    Pred::HeroPosIn(pos_bit(pos)),
                    Pred::RaiseAvail,
                ]),
                act_raise.clone(),
                desc,
            )
            .with_group("Preflop"),
        );
    }
    // Hidden legacy aliases preserved for saved user popups/formulas created before `EP1/EP2/MP` naming.
    for (legacy_id, pos, desc) in [
        ("RFI_UTG", Position::Utg, "Legacy alias for RFI_EP1."),
        ("RFI_UTG+1", Position::Utg1, "Legacy alias for RFI_EP2."),
        (
            "RFI_UTG+2",
            Position::Utg2,
            "Legacy alias for RFI_MP (7-max first seat / 8-max seat 2 / 9-max seat 3).",
        ),
    ] {
        reg.register_plain(
            PlainStatDef::freq(
                legacy_id,
                StatScope::Preflop,
                Pred::and(vec![
                    Pred::not(Pred::IsHuTable),
                    Pred::Unopened,
                    cmp_gt(NumericField::ToCallBb, 0.0),
                    Pred::HeroPosIn(pos_bit(pos)),
                    Pred::RaiseAvail,
                ]),
                act_raise.clone(),
                desc,
            )
            .with_group("Preflop"),
        );
    }
    reg.register_plain(
        PlainStatDef::freq(
            "RFI_HU",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::IsHuTable,
                Pred::not(Pred::HeroPosIn(pos_bit(Position::Bb))),
                Pred::Unopened,
                cmp_gt(NumericField::ToCallBb, 0.0),
                Pred::RaiseAvail,
            ]),
            act_raise.clone(),
            "RFI from BTN/SB on 2-max heads-up tables.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "RFI_EP",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::not(Pred::IsHuTable),
                Pred::Unopened,
                cmp_gt(NumericField::ToCallBb, 0.0),
                Pred::HeroPosIn(pos_bit(Position::Ep) | pos_bit(Position::Utg) | pos_bit(Position::Utg1)),
                Pred::RaiseAvail,
            ]),
            act_raise.clone(),
            "RFI from any Early Position (EP, EP1 or EP2; 8..10-max tables only).",
        )
        .with_group("Preflop"),
    );

    reg.register_plain(
        PlainStatDef::freq(
            "OPEN_LIMP",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::Unopened,
                cmp_gt(NumericField::ToCallBb, 0.0),
                Pred::not(Pred::CallIsAllIn),
            ]),
            act_call.clone(),
            "Call first in (includes SB completing; excludes all-in call and blind/straddle check).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "OPEN_LIMP_NO_SB",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::Unopened,
                Pred::not(Pred::IsHuTable),
                Pred::not(Pred::HeroPosIn(BLINDS_POS_MASK)),
                cmp_gt(NumericField::ToCallBb, 0.0),
                Pred::not(Pred::CallIsAllIn),
            ]),
            act_call.clone(),
            "Call first in from a non-blind position (3..9-max tables).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "LIMP",
            StatScope::Preflop,
            p.limp_opp.clone(),
            act_call.clone(),
            "Any limp as first action: first in or behind other limpers (excludes blind/straddle check and all-in calls).",
        )
        .with_group("Preflop"),
    );
    let limp_vs_raise_opp = Pred::and(vec![
        cmp_eq(NumericField::ActionNumOnStreet, 1.0),
        cmp_ge(NumericField::NBets, 1.0),
        cmp_gt(NumericField::ToCallBb, 0.0),
        Pred::HeroPrevOnStreet(HeroPrevMatch::HasCall),
        line_subseq("H.c[fL] O.r"),
    ]);
    reg.register_plain(
        PlainStatDef::freq(
            "LIMP_FOLD",
            StatScope::Preflop,
            limp_vs_raise_opp.clone(),
            act_fold.clone(),
            "Limped preflop as first action, faces an iso-raise/3-bet, folds.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "LIMP_CALL",
            StatScope::Preflop,
            limp_vs_raise_opp.clone(),
            act_call.clone(),
            "Limped preflop as first action, faces an iso-raise/3-bet, calls.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "LIMP_RAISE",
            StatScope::Preflop,
            Pred::and(vec![limp_vs_raise_opp, Pred::RaiseAvail]),
            act_raise.clone(),
            "Limped preflop as first action, faces an iso-raise, re-raises (own raise_avail denominator).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "LIMP_H2N",
            StatScope::Preflop,
            Pred::and(vec![
                cmp_eq(NumericField::ActionNumOnStreet, 0.0),
                cmp_eq(NumericField::NBets, 0.0),
                cmp_eq(NumericField::NShortAllins, 0.0),
                Pred::not(Pred::HeroPosIn(pos_bit(Position::Sb))),
                Pred::not(Pred::and(vec![Pred::IsHuTable, Pred::IsSbOnBtn])),
                cmp_gt(NumericField::ToCallBb, 0.0),
            ]),
            act_call.clone(),
            "Limp as Hand2Note counts it (first preflop call, no raise/short-allin before, not SB).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "STEAL",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::not(Pred::IsHuTable),
                Pred::Unopened,
                Pred::HeroPosIn(STEAL_POS_MASK),
                Pred::RaiseAvail,
            ]),
            act_raise.clone(),
            "RFI from CO, BTN or SB (3..9-max tables only).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "ISO_RAISE",
            StatScope::Preflop,
            p.iso_raise_opp.clone(),
            act_raise.clone(),
            "First raise of the street as first action over one or more limpers.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "COLD_CALL",
            StatScope::Preflop,
            p.cold_call_opp.clone(),
            act_call.clone(),
            "Call of a single open raise from a non-blind position (excludes SB/BB defense and calling an all-in).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "THREEBET",
            StatScope::Preflop,
            p.threebet_opp.clone(),
            act_raise.clone(),
            "Re-raise of a single raise (callers or not; own raise_avail denominator).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "THREEBET_NON_ALLIN",
            StatScope::Preflop,
            p.threebet_nai_opp.clone(),
            Pred::and(vec![act_raise.clone(), Pred::not(Pred::IsModeAllIn)]),
            "Re-raise of a single raise without going all-in (own nai_raise_avail denominator).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "THREEBET_ALLIN",
            StatScope::Preflop,
            p.threebet_opp.clone(),
            Pred::and(vec![act_raise.clone(), Pred::IsModeAllIn]),
            "All-in re-raise of a single raise (own raise_avail denominator).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "THREEBET_NO_CALLERS",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::not(Pred::HeroActedBeforeOnStreet),
                line_suffix("O.r[Rn]"),
                Pred::RaiseAvail,
            ]),
            act_raise.clone(),
            "Re-raise as first action directly after first raise (no callers, opener not all-in).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "COLD_CALL_NO_CALLERS",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::not(Pred::HeroActedBeforeOnStreet),
                line_suffix("O.r[Rn]"),
            ]),
            act_call.clone(),
            "Same spot as THREEBET_NO_CALLERS, calls.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "SQUEEZE_ONE_CALLER",
            StatScope::Preflop,
            Pred::and(vec![
                cmp_eq(NumericField::NBets, 1.0),
                cmp_eq(NumericField::NShortAllins, 0.0),
                Pred::OpenFirstIn,
                Pred::not(Pred::HeroActedBeforeOnStreet),
                line_suffix("O.r[fn] O.c[fn]"),
                Pred::RaiseAvail,
            ]),
            act_raise.clone(),
            "Re-raise as first action after a first-in open and one call, both first actions, neither all-in.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "FOLD_VS_OPEN",
            StatScope::Preflop,
            p.vs_open_first_opp.clone(),
            act_fold.clone(),
            "First action directly after a first-in open raise (no callers or short all-ins), folds.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "SQUEEZE",
            StatScope::Preflop,
            p.squeeze_opp.clone(),
            act_raise.clone(),
            "3-bet when at least one player has called the raise (excludes incomplete short all-ins with 0 real callers).",
        )
        .with_group("Preflop"),
    );

    let vs_3bet_opp = &p.vs_3bet_opp;
    reg.register_plain(
        PlainStatDef::freq(
            "FOLD_TO_3BET",
            StatScope::Preflop,
            vs_3bet_opp.clone(),
            act_fold.clone(),
            "Made first raise, faces exactly one full re-raise, folds.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CALL_3BET",
            StatScope::Preflop,
            vs_3bet_opp.clone(),
            act_call.clone(),
            "Same spot as FOLD_TO_3BET, calls.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "FOURBET",
            StatScope::Preflop,
            Pred::and(vec![vs_3bet_opp.clone(), Pred::RaiseAvail]),
            act_raise.clone(),
            "Same spot as FOLD_TO_3BET, raises (own raise_avail denominator).",
        )
        .with_group("Preflop"),
    );

    let after_rfi = line_suffix("H.r[FfR] O.r[f]");
    reg.register_plain(
        PlainStatDef::freq(
            "FOLD_TO_3BET_AFTER_RFI",
            StatScope::Preflop,
            after_rfi.clone(),
            act_fold.clone(),
            "Raised first in, next action was a re-raise by a fresh player (no callers), folds.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CALL_3BET_AFTER_RFI",
            StatScope::Preflop,
            after_rfi.clone(),
            act_call.clone(),
            "Same spot as FOLD_TO_3BET_AFTER_RFI, calls.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "FOURBET_NAI_AFTER_RFI",
            StatScope::Preflop,
            Pred::and(vec![after_rfi, Pred::NaiRaiseAvail]),
            Pred::and(vec![act_raise.clone(), Pred::not(Pred::IsModeAllIn)]),
            "Same spot, raises without going all-in (own nai_raise_avail denominator).",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "FOLD_TO_4BET_OF_OPENER",
            StatScope::Preflop,
            line_suffix("O1.r[f] H.r[f] O1.r"),
            act_fold.clone(),
            "Opponent raised, hero 3-bet as first action, same opponent 4-bet, folds.",
        )
        .with_group("Preflop"),
    );

    let vs_4bet_opp = &p.vs_4bet_opp;
    reg.register_plain(
        PlainStatDef::freq(
            "FOLD_TO_4BET",
            StatScope::Preflop,
            vs_4bet_opp.clone(),
            act_fold.clone(),
            "Hero made 3-bet as first action, faces a 4-bet, folds.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CALL_4BET",
            StatScope::Preflop,
            vs_4bet_opp.clone(),
            act_call.clone(),
            "Hero made 3-bet as first action, faces a 4-bet, calls.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "FIVEBET",
            StatScope::Preflop,
            Pred::and(vec![vs_4bet_opp.clone(), Pred::RaiseAvail]),
            act_raise.clone(),
            "Same spot as FOLD_TO_4BET, 5-bets (own raise_avail denominator).",
        )
        .with_group("Preflop"),
    );

    let bb_vs_steal = Pred::and(vec![
        Pred::not(Pred::IsHuTable),
        Pred::HeroPosIn(pos_bit(Position::Bb)),
        p.vs_open_first_opp.clone(),
        Pred::OpenerPosIn(STEAL_POS_MASK),
    ]);
    reg.register_plain(
        PlainStatDef::freq(
            "BB_FOLD_VS_STEAL",
            StatScope::Preflop,
            bb_vs_steal.clone(),
            act_fold.clone(),
            "BB faces a first-in raise from CO, BTN or SB with no callers (3..9m), folds.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "BB_CALL_VS_STEAL",
            StatScope::Preflop,
            bb_vs_steal.clone(),
            act_call.clone(),
            "BB faces a steal with no callers (3..9m), calls.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "BB_3BET_VS_STEAL",
            StatScope::Preflop,
            Pred::and(vec![bb_vs_steal, Pred::RaiseAvail]),
            act_raise.clone(),
            "BB faces a steal with no callers (3..9m), 3-bets (own raise_avail denominator).",
        )
        .with_group("Preflop"),
    );

    let sb_vs_steal = Pred::and(vec![
        Pred::not(Pred::IsHuTable),
        Pred::HeroPosIn(pos_bit(Position::Sb)),
        p.vs_open_first_opp.clone(),
        Pred::OpenerPosIn(pos_bit(Position::Co) | pos_bit(Position::Btn)),
    ]);
    reg.register_plain(
        PlainStatDef::freq(
            "SB_FOLD_VS_STEAL",
            StatScope::Preflop,
            sb_vs_steal.clone(),
            act_fold.clone(),
            "SB faces a first-in raise from CO or BTN with no callers (3..9m), folds.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "SB_CALL_VS_STEAL",
            StatScope::Preflop,
            sb_vs_steal.clone(),
            act_call.clone(),
            "SB faces a steal from CO or BTN with no callers (3..9m), calls.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "SB_3BET_VS_STEAL",
            StatScope::Preflop,
            Pred::and(vec![sb_vs_steal, Pred::RaiseAvail]),
            act_raise.clone(),
            "SB faces a steal from CO or BTN with no callers (3..9m), 3-bets.",
        )
        .with_group("Preflop"),
    );

    let bb_vs_open = Pred::and(vec![
        Pred::not(Pred::IsHuTable),
        Pred::HeroPosIn(pos_bit(Position::Bb)),
        p.vs_open_first_opp.clone(),
    ]);
    reg.register_plain(
        PlainStatDef::freq(
            "BB_FOLD_VS_OPEN",
            StatScope::Preflop,
            bb_vs_open.clone(),
            act_fold.clone(),
            "BB faces any first-in open raise with no callers (3..9m), folds.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "BB_CALL_VS_OPEN",
            StatScope::Preflop,
            bb_vs_open.clone(),
            act_call.clone(),
            "BB faces any first-in open raise with no callers (3..9m), calls.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "BB_3BET_VS_OPEN",
            StatScope::Preflop,
            Pred::and(vec![bb_vs_open, Pred::RaiseAvail]),
            act_raise.clone(),
            "BB faces any first-in open raise with no callers (3..9m), 3-bets.",
        )
        .with_group("Preflop"),
    );

    let sb_vs_open = Pred::and(vec![
        Pred::not(Pred::IsHuTable),
        Pred::HeroPosIn(pos_bit(Position::Sb)),
        p.vs_open_first_opp.clone(),
    ]);
    reg.register_plain(
        PlainStatDef::freq(
            "SB_FOLD_VS_OPEN",
            StatScope::Preflop,
            sb_vs_open.clone(),
            act_fold.clone(),
            "SB faces any first-in open raise with no callers (3..9m), folds.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "SB_CALL_VS_OPEN",
            StatScope::Preflop,
            sb_vs_open.clone(),
            act_call.clone(),
            "SB faces any first-in open raise with no callers (3..9m), calls.",
        )
        .with_group("Preflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "SB_3BET_VS_OPEN",
            StatScope::Preflop,
            Pred::and(vec![sb_vs_open, Pred::RaiseAvail]),
            act_raise.clone(),
            "SB faces any first-in open raise with no callers (3..9m), 3-bets.",
        )
        .with_group("Preflop"),
    );

    // =========================================================================
    // 3. Postflop (exact hh888 postflop stats + IP/OOP & full branch closure)
    // =========================================================================
    let first_to_bet = &p.first_to_bet;

    reg.register_plain(
        PlainStatDef::freq(
            "CBET_FLOP",
            StatScope::Flop,
            p.cbet_flop_opp.clone(),
            act_bet.clone(),
            "Last preflop raiser, nobody has bet the flop before him, bets.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_FLOP_IP",
            StatScope::Flop,
            Pred::and(vec![Pred::IsPfa, Pred::IsIpAll, first_to_bet.clone()]),
            act_bet.clone(),
            "CBet Flop in position.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_FLOP_OOP",
            StatScope::Flop,
            Pred::and(vec![Pred::IsPfa, Pred::IsOopAll, first_to_bet.clone()]),
            act_bet.clone(),
            "CBet Flop out of position.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_TURN",
            StatScope::Turn,
            p.cbet_turn_opp.clone(),
            act_bet.clone(),
            "Preflop raiser bet flop without being raised, nobody bet turn before him, bets.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_TURN_IP",
            StatScope::Turn,
            Pred::and(vec![
                Pred::IsPfa,
                Pred::IsIpAll,
                Pred::HeroStreetLine {
                    street: Street::Flop,
                    line: StreetLineMatch::SingleBet,
                },
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "CBet Turn in position.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_TURN_OOP",
            StatScope::Turn,
            Pred::and(vec![
                Pred::IsPfa,
                Pred::IsOopAll,
                Pred::HeroStreetLine {
                    street: Street::Flop,
                    line: StreetLineMatch::SingleBet,
                },
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "CBet Turn out of position.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_RIVER",
            StatScope::River,
            p.cbet_river_opp.clone(),
            act_bet.clone(),
            "Preflop raiser bet flop and turn without being raised, bets river.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_RIVER_IP",
            StatScope::River,
            Pred::and(vec![
                Pred::IsPfa,
                Pred::IsIpAll,
                Pred::HeroStreetLine {
                    street: Street::Flop,
                    line: StreetLineMatch::SingleBet,
                },
                Pred::HeroStreetLine {
                    street: Street::Turn,
                    line: StreetLineMatch::SingleBet,
                },
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "CBet River in position.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_RIVER_OOP",
            StatScope::River,
            Pred::and(vec![
                Pred::IsPfa,
                Pred::IsOopAll,
                Pred::HeroStreetLine {
                    street: Street::Flop,
                    line: StreetLineMatch::SingleBet,
                },
                Pred::HeroStreetLine {
                    street: Street::Turn,
                    line: StreetLineMatch::SingleBet,
                },
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "CBet River out of position.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "DELAYED_CBET_TURN",
            StatScope::Turn,
            p.delayed_cbet_opp.clone(),
            act_bet.clone(),
            "Flop was checked through, preflop raiser bets the turn first.",
        )
        .with_group("Postflop"),
    );

    reg.register_plain(
        PlainStatDef::freq(
            "FOLD_TO_CBET_FLOP",
            StatScope::Flop,
            p.vs_cbet_flop.clone(),
            act_fold.clone(),
            "Faces first flop bet made by PFA, folds.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CALL_CBET_FLOP",
            StatScope::Flop,
            p.vs_cbet_flop.clone(),
            act_call.clone(),
            "Faces first flop bet made by PFA, calls.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "RAISE_CBET_FLOP",
            StatScope::Flop,
            Pred::and(vec![p.vs_cbet_flop.clone(), Pred::RaiseAvail]),
            act_raise.clone(),
            "Faces first flop bet made by PFA, raises (own raise_avail denominator).",
        )
        .with_group("Postflop"),
    );

    reg.register_plain(
        PlainStatDef::freq(
            "FOLD_TO_CBET_TURN",
            StatScope::Turn,
            p.vs_cbet_turn.clone(),
            act_fold.clone(),
            "Called flop cbet, faces turn cbet by PFA, folds.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CALL_CBET_TURN",
            StatScope::Turn,
            p.vs_cbet_turn.clone(),
            act_call.clone(),
            "Called flop cbet, faces turn cbet by PFA, calls.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "RAISE_CBET_TURN",
            StatScope::Turn,
            Pred::and(vec![p.vs_cbet_turn.clone(), Pred::RaiseAvail]),
            act_raise.clone(),
            "Called flop cbet, faces turn cbet by PFA, raises.",
        )
        .with_group("Postflop"),
    );

    reg.register_plain(
        PlainStatDef::freq(
            "FOLD_TO_CBET_RIVER",
            StatScope::River,
            p.vs_cbet_river.clone(),
            act_fold.clone(),
            "Called flop & turn cbets, faces river cbet by PFA, folds.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CALL_CBET_RIVER",
            StatScope::River,
            p.vs_cbet_river.clone(),
            act_call.clone(),
            "Called flop & turn cbets, faces river cbet by PFA, calls.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "RAISE_CBET_RIVER",
            StatScope::River,
            Pred::and(vec![p.vs_cbet_river.clone(), Pred::RaiseAvail]),
            act_raise.clone(),
            "Called flop & turn cbets, faces river cbet by PFA, raises.",
        )
        .with_group("Postflop"),
    );

    reg.register_plain(
        PlainStatDef::freq(
            "DONK_FLOP",
            StatScope::Flop,
            p.donk_flop_opp.clone(),
            act_bet.clone(),
            "Acts before PFA on the flop and bets into him (PFA not all-in).",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "DONK_TURN",
            StatScope::Turn,
            p.donk_turn_opp.clone(),
            act_bet.clone(),
            "Bets turn OOP into PFA who bet the flop unraised.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "DONK_RIVER",
            StatScope::River,
            p.donk_river_opp.clone(),
            act_bet.clone(),
            "Bets river OOP into PFA who bet the turn unraised.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "BET_VS_MISSED_CBET_FLOP",
            StatScope::Flop,
            p.bet_vs_missed_cbet_flop_opp.clone(),
            act_bet.clone(),
            "PFA checked the flop, player acts after him and bets.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "BET_VS_MISSED_CBET_TURN",
            StatScope::Turn,
            p.bet_vs_dbl_missed_cbet_opp.clone(),
            act_bet.clone(),
            "Flop was checked through, PFA checked the turn, player acts after him and bets.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "PROBE_TURN",
            StatScope::Turn,
            p.probe_turn_opp.clone(),
            act_bet.clone(),
            "Flop was checked through, player acts before PFA on the turn and bets.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "PROBE_RIVER",
            StatScope::River,
            p.probe_river_opp.clone(),
            act_bet.clone(),
            "Called PFA's unraised flop c-bet, turn checked through, Hero acts OOP before PFA on river and bets.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "FLOAT_TURN",
            StatScope::Turn,
            p.float_turn_opp.clone(),
            act_bet.clone(),
            "Called PFA's unraised flop c-bet, PFA checks turn, Hero acts IP after PFA and bets.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "FLOAT_RIVER",
            StatScope::River,
            p.float_river_opp.clone(),
            act_bet.clone(),
            "Called PFA's unraised turn bet, PFA checks river, Hero acts IP after PFA and bets.",
        )
        .with_group("Postflop"),
    );

    reg.register_plain(
        PlainStatDef::freq(
            "CHECK_RAISE_FLOP",
            StatScope::Flop,
            p.check_raise_opp.clone(),
            act_raise.clone(),
            "Checked flop, faces first bet, raises (own raise_avail denominator).",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CHECK_RAISE_TURN",
            StatScope::Turn,
            p.check_raise_opp.clone(),
            act_raise.clone(),
            "Checked turn, faces first bet, raises.",
        )
        .with_group("Postflop"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CHECK_RAISE_RIVER",
            StatScope::River,
            p.check_raise_opp.clone(),
            act_raise.clone(),
            "Checked river, faces first bet, raises.",
        )
        .with_group("Postflop"),
    );
    for (st_name, scope) in [
        ("FLOP", StatScope::Flop),
        ("TURN", StatScope::Turn),
        ("RIVER", StatScope::River),
    ] {
        reg.register_plain(
            PlainStatDef::freq(
                format!("FOLD_TO_XR_{st_name}"),
                scope,
                Pred::and(vec![
                    cmp_eq(NumericField::NBets, 2.0),
                    cmp_eq(NumericField::ActionNumOnStreet, 1.0),
                    Pred::HeroPrevOnStreet(HeroPrevMatch::HasBetOrRaise),
                    line_subseq("O1.x H.b O1.r"),
                ]),
                act_fold.clone(),
                format!("Bet {} after opponent checked, opponent check-raised, folds (ev_from_node == 0.00 bb).", st_name.to_ascii_lowercase()),
            )
            .with_group("Postflop"),
        );
    }

    let vs_first_bet = &p.facing_bet;
    for (st_name, scope) in [
        ("FLOP", StatScope::Flop),
        ("TURN", StatScope::Turn),
        ("RIVER", StatScope::River),
    ] {
        let lower = st_name.to_ascii_lowercase();
        reg.register_plain(
            PlainStatDef::freq(
                format!("BET_{st_name}"),
                scope,
                first_to_bet.clone(),
                act_bet.clone(),
                format!("First decision on the {lower} with no bet in front, bets."),
            )
            .with_group("Postflop"),
        );
        reg.register_plain(
            PlainStatDef::freq(
                format!("FOLD_VS_BET_{st_name}"),
                scope,
                vs_first_bet.clone(),
                act_fold.clone(),
                format!("Faces first bet of the {lower}, folds."),
            )
            .with_group("Postflop"),
        );
        reg.register_plain(
            PlainStatDef::freq(
                format!("CALL_VS_BET_{st_name}"),
                scope,
                vs_first_bet.clone(),
                act_call.clone(),
                format!("Faces first bet of the {lower}, calls."),
            )
            .with_group("Postflop"),
        );
        reg.register_plain(
            PlainStatDef::freq(
                format!("RAISE_VS_BET_{st_name}"),
                scope,
                Pred::and(vec![vs_first_bet.clone(), Pred::RaiseAvail]),
                act_raise.clone(),
                format!("Faces first bet of the {lower}, raises (own raise_avail denominator)."),
            )
            .with_group("Postflop"),
        );
        reg.register_plain(
            PlainStatDef::freq(
                format!("FOLD_TO_RAISE_{st_name}"),
                scope,
                p.facing_raise.clone(),
                act_fold.clone(),
                format!("Bet or raised on the {lower}, faces a raise, folds."),
            )
            .with_group("Postflop"),
        );
        reg.register_plain(
            PlainStatDef::freq(
                format!("CALL_RAISE_{st_name}"),
                scope,
                p.facing_raise.clone(),
                act_call.clone(),
                format!("Bet or raised on the {lower}, faces a raise, calls."),
            )
            .with_group("Postflop"),
        );
        reg.register_plain(
            PlainStatDef::freq(
                format!("RERAISE_{st_name}"),
                scope,
                Pred::and(vec![p.facing_raise.clone(), Pred::RaiseAvail]),
                act_raise.clone(),
                format!("Bet or raised on the {lower}, faces a raise, re-raises (own raise_avail denominator)."),
            )
            .with_group("Postflop"),
        );
    }

    // ---- SRP / 3BP HU lines matching hh888/stats.py lines 222-248 ----
    let rfi_line = line_on(Street::Preflop, "H.r[n]", LineAnchor::ExactThenOppCalls);
    let call_line = line_on(Street::Preflop, "O1.r H.c", LineAnchor::Exact);
    let tbp_line = line_on(Street::Preflop, "O1.r[n] H.r O1.c", LineAnchor::Exact);
    let n_flop_2 = cmp_eq(NumericField::NFlop, 2.0);

    reg.register_plain(
        PlainStatDef::freq(
            "CBET_FLOP_SRP_HU_IP",
            StatScope::Flop,
            Pred::and(vec![
                rfi_line.clone(),
                n_flop_2.clone(),
                Pred::IsIpAll,
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "Raised first in, 2 players on flop, IP, checked to: bets.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_FLOP_SRP_HU_OOP",
            StatScope::Flop,
            Pred::and(vec![
                rfi_line.clone(),
                n_flop_2.clone(),
                Pred::IsOopAll,
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "Raised first in, 2 players on flop, OOP: bets.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_TURN_SRP_HU_IP",
            StatScope::Turn,
            Pred::and(vec![
                rfi_line.clone(),
                n_flop_2.clone(),
                Pred::HeroStreetLine {
                    street: Street::Flop,
                    line: StreetLineMatch::SingleBet,
                },
                Pred::IsIpAll,
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "SRP HU IP, bet flop and was called: bets turn.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_TURN_SRP_HU_OOP",
            StatScope::Turn,
            Pred::and(vec![
                rfi_line.clone(),
                n_flop_2.clone(),
                Pred::HeroStreetLine {
                    street: Street::Flop,
                    line: StreetLineMatch::SingleBet,
                },
                Pred::IsOopAll,
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "SRP HU OOP, bet flop and was called: bets turn.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_RIVER_SRP_HU_IP",
            StatScope::River,
            Pred::and(vec![
                rfi_line.clone(),
                n_flop_2.clone(),
                Pred::HeroStreetLine {
                    street: Street::Flop,
                    line: StreetLineMatch::SingleBet,
                },
                Pred::HeroStreetLine {
                    street: Street::Turn,
                    line: StreetLineMatch::SingleBet,
                },
                Pred::IsIpAll,
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "SRP HU IP, bet flop and turn: bets river.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_RIVER_SRP_HU_OOP",
            StatScope::River,
            Pred::and(vec![
                rfi_line.clone(),
                n_flop_2.clone(),
                Pred::HeroStreetLine {
                    street: Street::Flop,
                    line: StreetLineMatch::SingleBet,
                },
                Pred::HeroStreetLine {
                    street: Street::Turn,
                    line: StreetLineMatch::SingleBet,
                },
                Pred::IsOopAll,
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "SRP HU OOP, bet flop and turn: bets river.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "DELAYED_CBET_TURN_SRP_HU_IP",
            StatScope::Turn,
            Pred::and(vec![
                rfi_line,
                n_flop_2.clone(),
                line_on(Street::Flop, "O1.x H.x", LineAnchor::Exact),
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "SRP HU IP, flop checked through: bets turn when checked to.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "DONK_FLOP_SRP_HU",
            StatScope::Flop,
            Pred::and(vec![
                call_line.clone(),
                n_flop_2.clone(),
                Pred::IsOopAll,
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "Called first-in raise, 2 players on flop, OOP: bets into raiser.",
        )
        .with_group("Postflop Lines"),
    );
    let vs_cbet_srp_hu_oop = Pred::and(vec![
        call_line.clone(),
        n_flop_2.clone(),
        line_on(Street::Flop, "H.x O1.b", LineAnchor::Exact),
    ]);
    reg.register_plain(
        PlainStatDef::freq(
            "FOLD_TO_CBET_FLOP_SRP_HU_OOP",
            StatScope::Flop,
            vs_cbet_srp_hu_oop.clone(),
            act_fold.clone(),
            "SRP HU OOP caller, checked, raiser bet: folds.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CALL_CBET_FLOP_SRP_HU_OOP",
            StatScope::Flop,
            vs_cbet_srp_hu_oop.clone(),
            act_call.clone(),
            "SRP HU OOP caller, checked, raiser bet: calls.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "RAISE_CBET_FLOP_SRP_HU_OOP",
            StatScope::Flop,
            Pred::and(vec![vs_cbet_srp_hu_oop, Pred::RaiseAvail]),
            act_raise.clone(),
            "SRP HU OOP caller, checked, raiser bet: raises (own raise_avail denominator).",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "PROBE_TURN_SRP_HU_OOP",
            StatScope::Turn,
            Pred::and(vec![
                call_line,
                Pred::HeroStreetLine {
                    street: Street::Flop,
                    line: StreetLineMatch::SingleCheck,
                },
                Pred::IsHuStreet,
                Pred::IsOopAll,
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "SRP HU OOP caller, flop checked through: bets turn first.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_FLOP_3BP_HU",
            StatScope::Flop,
            Pred::and(vec![tbp_line.clone(), n_flop_2.clone(), first_to_bet.clone()]),
            act_bet.clone(),
            "3-bet a first-in raise, opener called, 2 players on flop: bets flop.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "CBET_TURN_3BP_HU",
            StatScope::Turn,
            Pred::and(vec![
                tbp_line,
                n_flop_2,
                Pred::HeroStreetLine {
                    street: Street::Flop,
                    line: StreetLineMatch::SingleBet,
                },
                first_to_bet.clone(),
            ]),
            act_bet.clone(),
            "3BP HU, bet flop and was called: bets turn.",
        )
        .with_group("Postflop Lines"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "AFQ",
            StatScope::Postflop,
            Pred::ActionIs(ActionMask::AFQ_DENOM),
            Pred::ActionIs(ActionMask::AGGR),
            "Aggression frequency: bets and raises among all postflop bets, raises, calls and folds.",
        )
        .with_every(true)
        .with_group("Aggression"),
    );

    // Built-in convenience expression stats (exact unrounded formulas)
    if let Ok(e) = ExpressionStatDef::parse("PFR_VPIP_RATIO", "if(Value(VPIP) > 0, Value(PFR) / Value(VPIP) * 100, NO_DATA)") {
        reg.register_expression(e.with_group("Derived").with_description("PFR / VPIP ratio (%)."));
    }
    if let Ok(e) = ExpressionStatDef::parse("ALLIN_EV_DIFF_BB", "EVTotalNetBB(HANDS) - AmountWon(HANDS)") {
        reg.register_expression(e.with_group("Winrate").with_description("All-in EV minus actual net BB."));
    }

    reg
}

// ============================================================================
// 94 Clean Portrait Axes (`portrait-cubes`) for AntiFraud & Player Portraits
// ============================================================================

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PortraitGroup {
    pub id: String,
    pub label: String,
    pub stat_keys: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PortraitCubesPack {
    pub id: String,
    pub label: String,
    /// Clean ordered 94 stat keys for the `portrait-cubes` antifraud vector.
    pub stat_keys: Vec<String>,
    pub groups: Vec<PortraitGroup>,
    pub registry: StatRegistry,
}

impl PortraitCubesPack {
    pub fn axis_count(&self) -> usize {
        self.stat_keys.len()
    }
}

/// Build the clean **94-axis `portrait-cubes`** pack without overlapping RFI buckets,
/// duplicates, or complement bloat.
pub fn portrait_cubes_pack() -> PortraitCubesPack {
    let p = BuiltinPreds::new();
    let mut reg = StatRegistry::new();
    // Register `HANDS` so AntiFraud portraits can compute filtered hand counts in the same engine pass
    // without adding a dedicated axis card to `stat_keys`.
    reg.register_plain(
        PlainStatDef::count(
            "HANDS",
            StatScope::Hand,
            Pred::True,
            "Hands in which the player was dealt cards.",
        )
        .with_group("Hand"),
    );

    let mut keys: Vec<String> = Vec::with_capacity(94);
    let mut add = |def: PlainStatDef| {
        keys.push(def.id.clone());
        reg.register_plain(def);
    };

    let act_fold = &p.act_fold;
    let act_check = &p.act_check;
    let act_call = &p.act_call;
    let act_bet = &p.act_bet;
    let act_raise = &p.act_raise;
    let first_to_bet = &p.first_to_bet;
    let facing_bet = &p.facing_bet;
    let facing_raise = &p.facing_raise;
    let facing_any_bet_or_raise = Pred::and(vec![
        cmp_ge(NumericField::NBets, 1.0),
        cmp_gt(NumericField::ToCallBb, 0.0),
    ]);
    let opp_checked_before = &p.opp_checked_before;

    // ---- Preflop (31 axes) ----
    add(PlainStatDef::freq("VPIP", StatScope::Hand, Pred::ActedPre, Pred::Vpip, "VPIP").with_group("Preflop"));
    add(PlainStatDef::freq("PFR", StatScope::Hand, Pred::ActedPre, Pred::Pfr, "PFR").with_group("Preflop"));
    add(
        PlainStatDef::freq(
            "RFI",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::not(Pred::HeroPosIn(pos_bit(Position::Bb))),
                Pred::Unopened,
                cmp_gt(NumericField::ToCallBb, 0.0),
                Pred::RaiseAvail,
            ]),
            act_raise.clone(),
            "RFI",
        )
        .with_group("Preflop"),
    );
    add(PlainStatDef::freq("3Bet", StatScope::Preflop, p.threebet_opp.clone(), act_raise.clone(), "3Bet").with_group("Preflop"));
    add(PlainStatDef::freq("4Bet", StatScope::Preflop, Pred::and(vec![p.vs_3bet_opp.clone(), Pred::RaiseAvail]), act_raise.clone(), "4Bet").with_group("Preflop"));
    add(PlainStatDef::freq("Fold to 3Bet", StatScope::Preflop, p.vs_3bet_opp.clone(), act_fold.clone(), "Fold to 3Bet").with_group("Preflop"));
    add(PlainStatDef::freq("Call 3Bet", StatScope::Preflop, p.vs_3bet_opp.clone(), act_call.clone(), "Call 3Bet").with_group("Preflop"));
    add(PlainStatDef::freq("Fold to 4Bet", StatScope::Preflop, p.vs_4bet_opp.clone(), act_fold.clone(), "Fold to 4Bet").with_group("Preflop"));
    add(PlainStatDef::freq("Call 4Bet", StatScope::Preflop, p.vs_4bet_opp.clone(), act_call.clone(), "Call 4Bet").with_group("Preflop"));
    add(PlainStatDef::freq("5Bet", StatScope::Preflop, Pred::and(vec![p.vs_4bet_opp.clone(), Pred::RaiseAvail]), act_raise.clone(), "5Bet").with_group("Preflop"));
    add(PlainStatDef::freq("Fold to Open", StatScope::Preflop, p.vs_open_first_opp.clone(), act_fold.clone(), "Fold to Open").with_group("Preflop"));
    add(
        PlainStatDef::freq(
            "Fold Preflop",
            StatScope::Preflop,
            Pred::and(vec![
                cmp_eq(NumericField::ActionNumOnStreet, 0.0),
                cmp_gt(NumericField::ToCallBb, 0.0),
            ]),
            act_fold.clone(),
            "Folds on first preflop decision when facing chips to call (excludes free BB check).",
        )
        .with_group("Preflop"),
    );
    add(PlainStatDef::freq("Cold Call", StatScope::Preflop, p.cold_call_opp.clone(), act_call.clone(), "Cold Call").with_group("Preflop"));
    add(PlainStatDef::freq("Call vs Open", StatScope::Preflop, p.vs_open_first_opp.clone(), act_call.clone(), "Call vs Open").with_group("Preflop"));
    add(PlainStatDef::freq("Squeeze", StatScope::Preflop, p.squeeze_opp.clone(), act_raise.clone(), "Squeeze").with_group("Preflop"));
    add(PlainStatDef::freq("Limp", StatScope::Preflop, p.limp_opp.clone(), act_call.clone(), "Limp").with_group("Preflop"));
    add(PlainStatDef::freq("Isolate", StatScope::Preflop, p.iso_raise_opp.clone(), act_raise.clone(), "Isolate").with_group("Preflop"));
    add(
        PlainStatDef::freq(
            "BB Check",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::HeroPosIn(pos_bit(Position::Bb)),
                cmp_eq(NumericField::NBets, 0.0),
                cmp_eq(NumericField::ToCallBb, 0.0),
                cmp_eq(NumericField::ActionNumOnStreet, 0.0),
            ]),
            act_check.clone(),
            "BB checks preflop when facing no raise or short all-in (to_call == 0).",
        )
        .with_group("Preflop"),
    );

    // Clean non-overlapping 3..9m RFI positions (UTG, UTG+1, MP, LJ, HJ, CO, BTN, SB) + isolated RFI HU
    for (name, pos) in [
        ("RFI UTG", Position::Utg),
        ("RFI UTG+1", Position::Utg1),
        ("RFI MP", Position::Utg2),
        ("RFI LJ", Position::Lj),
        ("RFI HJ", Position::Hj),
        ("RFI CO", Position::Co),
        ("RFI BTN", Position::Btn),
        ("RFI SB", Position::Sb),
    ] {
        add(
            PlainStatDef::freq(
                name,
                StatScope::Preflop,
                Pred::and(vec![
                    Pred::not(Pred::IsHuTable),
                    Pred::Unopened,
                    cmp_gt(NumericField::ToCallBb, 0.0),
                    Pred::HeroPosIn(pos_bit(pos)),
                    Pred::RaiseAvail,
                ]),
                act_raise.clone(),
                name,
            )
            .with_group("Preflop"),
        );
    }
    add(
        PlainStatDef::freq(
            "RFI HU",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::IsHuTable,
                Pred::not(Pred::HeroPosIn(pos_bit(Position::Bb))),
                Pred::Unopened,
                cmp_gt(NumericField::ToCallBb, 0.0),
                Pred::RaiseAvail,
            ]),
            act_raise.clone(),
            "RFI HU",
        )
        .with_group("Preflop"),
    );

    add(PlainStatDef::freq(
        "3Bet Non-Allin",
        StatScope::Preflop,
        p.threebet_nai_opp.clone(),
        Pred::and(vec![act_raise.clone(), Pred::not(Pred::IsModeAllIn)]),
        "3Bet Non-Allin",
    )
    .with_group("Preflop"));
    add(PlainStatDef::freq(
        "3Bet Allin",
        StatScope::Preflop,
        p.threebet_opp.clone(),
        Pred::and(vec![act_raise.clone(), Pred::IsModeAllIn]),
        "3Bet Allin",
    )
    .with_group("Preflop"));
    add(PlainStatDef::freq(
        "Fold BB to Open",
        StatScope::Preflop,
        Pred::and(vec![
            Pred::not(Pred::IsHuTable),
            Pred::HeroPosIn(pos_bit(Position::Bb)),
            p.vs_open_first_opp.clone(),
        ]),
        act_fold.clone(),
        "Fold BB to Open (3..9m)",
    )
    .with_group("Preflop"));
    add(PlainStatDef::freq(
        "Fold SB to Open",
        StatScope::Preflop,
        Pred::and(vec![
            Pred::not(Pred::IsHuTable),
            Pred::HeroPosIn(pos_bit(Position::Sb)),
            p.vs_open_first_opp.clone(),
        ]),
        act_fold.clone(),
        "Fold SB to Open (3..9m)",
    )
    .with_group("Preflop"));

    // ---- Postflop Aggressor (19 axes) & Defense / vs Raise / Caller Lines / Overall ----
    add(PlainStatDef::freq("CBet Flop", StatScope::Flop, p.cbet_flop_opp.clone(), act_bet.clone(), "CBet Flop").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Fold to CBet", StatScope::Flop, p.vs_cbet_flop.clone(), act_fold.clone(), "Fold to CBet").with_group("Postflop Defender"));
    add(PlainStatDef::freq("Call CBet", StatScope::Flop, p.vs_cbet_flop.clone(), act_call.clone(), "Call CBet").with_group("Postflop Defender"));
    add(PlainStatDef::freq("Raise CBet", StatScope::Flop, Pred::and(vec![p.vs_cbet_flop.clone(), Pred::RaiseAvail]), act_raise.clone(), "Raise CBet").with_group("Postflop Defender"));

    add(PlainStatDef::freq("Donk Bet Flop", StatScope::Flop, p.donk_flop_opp.clone(), act_bet.clone(), "Donk Bet Flop").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Donk Bet Turn", StatScope::Turn, p.donk_turn_opp.clone(), act_bet.clone(), "Donk Bet Turn").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Donk Bet River", StatScope::River, p.donk_river_opp.clone(), act_bet.clone(), "Donk Bet River").with_group("Postflop Aggressor"));

    add(PlainStatDef::freq("Bet vs Missed CBet", StatScope::Flop, p.bet_vs_missed_cbet_flop_opp.clone(), act_bet.clone(), "Bet vs Missed CBet").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Bet vs Dbl Missed CBet", StatScope::Turn, p.bet_vs_dbl_missed_cbet_opp.clone(), act_bet.clone(), "Bet vs Double Missed CBet").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Double Barrel", StatScope::Turn, p.cbet_turn_opp.clone(), act_bet.clone(), "Double Barrel").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Delay CBet", StatScope::Turn, p.delayed_cbet_opp.clone(), act_bet.clone(), "Delayed CBet Turn").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Probe Turn", StatScope::Turn, p.probe_turn_opp.clone(), act_bet.clone(), "Probe Turn").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Triple Barrel", StatScope::River, p.cbet_river_opp.clone(), act_bet.clone(), "Triple Barrel").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Probe River", StatScope::River, p.probe_river_opp.clone(), act_bet.clone(), "Probe River").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Float Turn", StatScope::Turn, p.float_turn_opp.clone(), act_bet.clone(), "Float Turn").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Float River", StatScope::River, p.float_river_opp.clone(), act_bet.clone(), "Float River").with_group("Postflop Aggressor"));

    add(PlainStatDef::freq("Check-Raise Flop", StatScope::Flop, p.check_raise_opp.clone(), act_raise.clone(), "Check-Raise Flop").with_group("Postflop Defender"));
    add(PlainStatDef::freq("Check-Raise Turn", StatScope::Turn, p.check_raise_opp.clone(), act_raise.clone(), "Check-Raise Turn").with_group("Postflop Defender"));
    add(PlainStatDef::freq("Check-Raise River", StatScope::River, p.check_raise_opp.clone(), act_raise.clone(), "Check-Raise River").with_group("Postflop Defender"));

    // vs Raise (9 axes)
    for (st_name, scope) in [("Flop", StatScope::Flop), ("Turn", StatScope::Turn), ("River", StatScope::River)] {
        add(PlainStatDef::freq(format!("Fold to Raise {st_name}"), scope, facing_raise.clone(), act_fold.clone(), format!("Fold to Raise {st_name}")).with_group("vs Raise"));
        add(PlainStatDef::freq(format!("Call Raise {st_name}"), scope, facing_raise.clone(), act_call.clone(), format!("Call Raise {st_name}")).with_group("vs Raise"));
        add(PlainStatDef::freq(format!("Reraise {st_name}"), scope, Pred::and(vec![facing_raise.clone(), Pred::RaiseAvail]), act_raise.clone(), format!("Reraise {st_name}")).with_group("vs Raise"));
    }

    // Fold / Call to Bet (6 axes)
    for (st_name, scope) in [("Flop", StatScope::Flop), ("Turn", StatScope::Turn), ("River", StatScope::River)] {
        add(PlainStatDef::freq(format!("Fold to Bet {st_name}"), scope, facing_bet.clone(), act_fold.clone(), format!("Fold to Bet {st_name}")).with_group("Postflop Defender"));
        add(PlainStatDef::freq(format!("Call Bet {st_name}"), scope, facing_bet.clone(), act_call.clone(), format!("Call Bet {st_name}")).with_group("Postflop Defender"));
    }

    // Bet vs Opp Check Flop
    add(PlainStatDef::freq("Bet vs Opp Check Flop", StatScope::Flop, opp_checked_before.clone(), act_bet.clone(), "Bet vs Opp Check Flop").with_group("Caller Lines"));

    // Generic Bet / Raise / Fold / Call per street (`every_decision=true` on facing_any_bet_or_raise so Fold + Call + Raise <= 100%)
    add(PlainStatDef::freq("Bet Flop", StatScope::Flop, first_to_bet.clone(), act_bet.clone(), "Bet Flop").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Bet Turn", StatScope::Turn, first_to_bet.clone(), act_bet.clone(), "Bet Turn").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Bet River", StatScope::River, first_to_bet.clone(), act_bet.clone(), "Bet River").with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Raise Flop", StatScope::Flop, Pred::and(vec![facing_any_bet_or_raise.clone(), Pred::RaiseAvail]), act_raise.clone(), "Raise Flop").with_every(true).with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Raise Turn", StatScope::Turn, Pred::and(vec![facing_any_bet_or_raise.clone(), Pred::RaiseAvail]), act_raise.clone(), "Raise Turn").with_every(true).with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Raise River", StatScope::River, Pred::and(vec![facing_any_bet_or_raise.clone(), Pred::RaiseAvail]), act_raise.clone(), "Raise River").with_every(true).with_group("Postflop Aggressor"));
    add(PlainStatDef::freq("Fold Flop", StatScope::Flop, facing_any_bet_or_raise.clone(), act_fold.clone(), "Fold Flop").with_every(true).with_group("Postflop Defender"));
    add(PlainStatDef::freq("Fold Turn", StatScope::Turn, facing_any_bet_or_raise.clone(), act_fold.clone(), "Fold Turn").with_every(true).with_group("Postflop Defender"));
    add(PlainStatDef::freq("Fold River", StatScope::River, facing_any_bet_or_raise.clone(), act_fold.clone(), "Fold River").with_every(true).with_group("Postflop Defender"));
    add(PlainStatDef::freq("Call Flop", StatScope::Flop, facing_any_bet_or_raise.clone(), act_call.clone(), "Call Flop").with_every(true).with_group("Postflop Defender"));
    add(PlainStatDef::freq("Call Turn", StatScope::Turn, facing_any_bet_or_raise.clone(), act_call.clone(), "Call Turn").with_every(true).with_group("Postflop Defender"));
    add(PlainStatDef::freq("Call River", StatScope::River, facing_any_bet_or_raise, act_call.clone(), "Call River").with_every(true).with_group("Postflop Defender"));

    // Overall (8 axes: WTSD, W$SD, WWSF, AFq, WS HU, LS HU, WN HU, LN HU)
    let hu_flop = Pred::and(vec![Pred::ActedFlop, cmp_eq(NumericField::NFlop, 2.0)]);
    add(PlainStatDef::freq("WTSD", StatScope::Hand, Pred::ActedFlop, Pred::Wtsd, "WTSD").with_group("Overall"));
    add(PlainStatDef::freq("W$SD", StatScope::Hand, Pred::and(vec![Pred::ActedFlop, Pred::Wtsd]), Pred::WonAtSd, "W$SD").with_group("Overall"));
    add(PlainStatDef::freq("WWSF", StatScope::Hand, Pred::ActedFlop, Pred::WonAnyPot, "WWSF").with_group("Overall"));
    add(
        PlainStatDef::freq(
            "AFq",
            StatScope::Postflop,
            Pred::ActionIs(ActionMask::AFQ_DENOM),
            Pred::ActionIs(ActionMask::AGGR),
            "Aggression frequency",
        )
        .with_every(true)
        .with_group("Overall"),
    );
    add(PlainStatDef::freq("WS HU", StatScope::Hand, hu_flop.clone(), Pred::and(vec![Pred::WentToSd, Pred::WonAtSd]), "Won at Showdown (HU flop)").with_group("Overall"));
    add(PlainStatDef::freq("LS HU", StatScope::Hand, hu_flop.clone(), Pred::and(vec![Pred::WentToSd, Pred::not(Pred::WonAtSd)]), "Lost at Showdown (HU flop)").with_group("Overall"));
    add(PlainStatDef::freq("WN HU", StatScope::Hand, hu_flop.clone(), Pred::and(vec![Pred::not(Pred::WentToSd), Pred::WonAnyPot]), "Won without Showdown (HU flop)").with_group("Overall"));
    add(PlainStatDef::freq("LN HU", StatScope::Hand, hu_flop, Pred::and(vec![Pred::not(Pred::WentToSd), Pred::not(Pred::WonAnyPot)]), "Lost without Showdown (HU flop)").with_group("Overall"));

    // Caller Lines (8 remaining axes)
    add(PlainStatDef::freq("Fold to DBarrel", StatScope::Turn, p.vs_cbet_turn.clone(), act_fold.clone(), "Fold to Double Barrel").with_group("Caller Lines"));
    add(PlainStatDef::freq("Call DBarrel", StatScope::Turn, p.vs_cbet_turn.clone(), act_call.clone(), "Call Double Barrel").with_group("Caller Lines"));
    add(PlainStatDef::freq("Raise DBarrel", StatScope::Turn, Pred::and(vec![p.vs_cbet_turn.clone(), Pred::RaiseAvail]), act_raise.clone(), "Raise Double Barrel").with_group("Caller Lines"));

    add(PlainStatDef::freq("Fold to TBarrel", StatScope::River, p.vs_cbet_river.clone(), act_fold.clone(), "Fold to Triple Barrel").with_group("Caller Lines"));
    add(PlainStatDef::freq("Call TBarrel", StatScope::River, p.vs_cbet_river.clone(), act_call.clone(), "Call Triple Barrel").with_group("Caller Lines"));
    add(PlainStatDef::freq("Raise TBarrel", StatScope::River, Pred::and(vec![p.vs_cbet_river.clone(), Pred::RaiseAvail]), act_raise.clone(), "Raise Triple Barrel").with_group("Caller Lines"));

    add(PlainStatDef::freq("Bet vs Opp Check Turn", StatScope::Turn, opp_checked_before.clone(), act_bet.clone(), "Bet vs Opp Check Turn").with_group("Caller Lines"));
    add(PlainStatDef::freq("Bet vs Opp Check River", StatScope::River, opp_checked_before.clone(), act_bet.clone(), "Bet vs Opp Check River").with_group("Caller Lines"));

    debug_assert_eq!(keys.len(), 94, "portrait-cubes must define exactly 94 clean axes");

    let groups = vec![
        PortraitGroup {
            id: "Preflop".into(),
            label: "Префлоп".into(),
            stat_keys: vec![
                "VPIP", "PFR", "RFI", "RFI UTG", "RFI UTG+1", "RFI MP", "RFI LJ",
                "RFI HJ", "RFI CO", "RFI BTN", "RFI SB", "RFI HU",
                "3Bet", "3Bet Non-Allin", "3Bet Allin", "4Bet", "5Bet",
                "Fold to 3Bet", "Call 3Bet", "Fold to 4Bet", "Call 4Bet",
                "Fold to Open", "Fold Preflop", "Fold BB to Open", "Fold SB to Open",
                "Cold Call", "Call vs Open", "Squeeze", "Limp", "Isolate", "BB Check",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        },
        PortraitGroup {
            id: "Postflop Aggressor".into(),
            label: "Агрессор".into(),
            stat_keys: vec![
                "CBet Flop", "Double Barrel", "Triple Barrel", "Delay CBet",
                "Donk Bet Flop", "Donk Bet Turn", "Donk Bet River",
                "Probe Turn", "Probe River", "Float Turn", "Float River",
                "Bet vs Missed CBet", "Bet vs Dbl Missed CBet",
                "Bet Flop", "Bet Turn", "Bet River", "Raise Flop", "Raise Turn", "Raise River",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        },
        PortraitGroup {
            id: "Postflop Defender".into(),
            label: "Защита".into(),
            stat_keys: vec![
                "Fold to CBet", "Call CBet", "Raise CBet",
                "Check-Raise Flop", "Check-Raise Turn", "Check-Raise River",
                "Fold to Bet Flop", "Call Bet Flop", "Fold to Bet Turn", "Call Bet Turn",
                "Fold to Bet River", "Call Bet River",
                "Fold Flop", "Fold Turn", "Fold River", "Call Flop", "Call Turn", "Call River",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        },
        PortraitGroup {
            id: "vs Raise".into(),
            label: "Против рейза".into(),
            stat_keys: vec![
                "Fold to Raise Flop", "Call Raise Flop", "Reraise Flop",
                "Fold to Raise Turn", "Call Raise Turn", "Reraise Turn",
                "Fold to Raise River", "Call Raise River", "Reraise River",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        },
        PortraitGroup {
            id: "Caller Lines".into(),
            label: "Колл-линии".into(),
            stat_keys: vec![
                "Fold to DBarrel", "Call DBarrel", "Raise DBarrel",
                "Fold to TBarrel", "Call TBarrel", "Raise TBarrel",
                "Bet vs Opp Check Flop", "Bet vs Opp Check Turn", "Bet vs Opp Check River",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        },
        PortraitGroup {
            id: "Overall".into(),
            label: "Итог".into(),
            stat_keys: vec![
                "WTSD", "W$SD", "WWSF", "AFq", "WS HU", "LS HU", "WN HU", "LN HU",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        },
    ];

    // Keep unused import check clean when Cash/MTT filter helpers are used externally
    let _ = (QueryFilter::new, GameFormat::Cash);

    PortraitCubesPack {
        id: "portrait-cubes".into(),
        label: "Встроенные HUD (кубы)".into(),
        stat_keys: keys,
        groups,
        registry: reg,
    }
}

/// Build the **52-stat public built-in registry** (`CORE_BUILTIN_STAT_IDS`).
pub fn core_builtin_pack() -> StatRegistry {
    let canon = canonical_pack();
    let mut core = StatRegistry::new();
    for &id in CORE_BUILTIN_STAT_IDS {
        if let Some(def) = canon.get(id) {
            match def {
                StatDef::Plain(p) => core.register_plain(p.clone()),
                StatDef::Expression(e) => core.register_expression(e.clone()),
            }
        }
    }
    core
}

/// Combined internal legacy/AntiFraud lookup registry (NOT the public UI catalog).
/// Preserves legacy saved popups and AntiFraud axes; public catalogs filter to [`CORE_BUILTIN_STAT_IDS`].
pub fn default_registry() -> StatRegistry {
    let mut reg = portrait_cubes_pack().registry;
    // Canonical pack takes precedence on shared names (e.g. VPIP/PFR/RFI/WTSD/WWSF/LIMP/SQUEEZE)
    reg.merge_from(&canonical_pack());
    reg
}
