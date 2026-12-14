use crate::room::Units;
use serde::{Deserialize, Serialize};

#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug, Serialize, Deserialize)]
pub enum Street {
    Preflop = 0,
    Flop = 1,
    Turn = 2,
    River = 3,
    Showdown = 4,
    Meta = 5,
}

impl Street {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Flop,
            2 => Self::Turn,
            3 => Self::River,
            4 => Self::Showdown,
            5 => Self::Meta,
            _ => Self::Preflop,
        }
    }

    pub const fn is_betting_street(self) -> bool {
        matches!(self, Self::Preflop | Self::Flop | Self::Turn | Self::River)
    }
}

#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
pub enum ActionKind {
    Unknown = 0,
    PostAnte = 1,
    PostSb = 2,
    PostBb = 3,
    PostDead = 4,
    PostStraddle = 5,
    PostAutoAllin = 6,

    Fold = 10,
    Check = 11,
    Call = 12,
    Bet = 13,
    Raise = 14,
    AllIn = 15,

    UncalledReturn = 20,
    Collect = 21,
    Show = 22,
    Muck = 23,
    CashOut = 24,
    SplashDrop = 25,

    ObserverEnter = 30,
    ObserverSitDown = 31,
    ObserverBuyin = 32,
}

impl ActionKind {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::PostAnte,
            2 => Self::PostSb,
            3 => Self::PostBb,
            4 => Self::PostDead,
            5 => Self::PostStraddle,
            6 => Self::PostAutoAllin,
            10 => Self::Fold,
            11 => Self::Check,
            12 => Self::Call,
            13 => Self::Bet,
            14 => Self::Raise,
            15 => Self::AllIn,
            20 => Self::UncalledReturn,
            21 => Self::Collect,
            22 => Self::Show,
            23 => Self::Muck,
            24 => Self::CashOut,
            25 => Self::SplashDrop,
            30 => Self::ObserverEnter,
            31 => Self::ObserverSitDown,
            32 => Self::ObserverBuyin,
            _ => Self::Unknown,
        }
    }

    pub const fn is_post(self) -> bool {
        matches!(
            self,
            Self::PostAnte
                | Self::PostSb
                | Self::PostBb
                | Self::PostDead
                | Self::PostStraddle
                | Self::PostAutoAllin
        )
    }

    pub const fn is_decision(self) -> bool {
        matches!(
            self,
            Self::Fold | Self::Check | Self::Call | Self::Bet | Self::Raise | Self::AllIn
        )
    }

    pub const fn is_aggressive(self) -> bool {
        matches!(self, Self::Bet | Self::Raise)
    }

    pub const fn is_vpip(self) -> bool {
        matches!(self, Self::Call | Self::Bet | Self::Raise | Self::AllIn)
    }
}

/// EventV2 bitflags (stored in `u32`).
pub mod ev_flags {
    pub const STRICT_ALLIN: u32 = 1 << 0;
    pub const H2N_ALLIN_15BB: u32 = 1 << 1;
    pub const EFFECTIVE_ALLIN: u32 = 1 << 2;
    pub const INCOMPLETE_ALLIN: u32 = 1 << 3;
    pub const RAISE_AVAIL: u32 = 1 << 4;
    pub const RAISE_NONALLIN_AVAIL: u32 = 1 << 5;
    pub const IS_IP_ALL: u32 = 1 << 6;
    pub const IS_OOP_ALL: u32 = 1 << 7;
    pub const REL_POS_FIRST: u32 = 1 << 8;
    pub const REL_POS_MIDDLE: u32 = 1 << 9;
    pub const REL_POS_LAST: u32 = 1 << 10;
    pub const IS_PFA: u32 = 1 << 11;
    pub const IS_FIRST_ACTOR_STREET: u32 = 1 << 12;
    pub const IS_LAST_AGGR_STREET: u32 = 1 << 13;
    pub const IS_VOLUNTARY: u32 = 1 << 14;
    pub const IS_AGGRESSIVE: u32 = 1 << 15;
    pub const FACING_ALLIN: u32 = 1 << 16;
    pub const SYNTHESIZED_FOLD: u32 = 1 << 17;
    pub const ALLIN_ON_POST: u32 = 1 << 18;
    /// Set whenever the room's raw hand history text explicitly marked the action as all-in
    /// (independent of strict `remaining_stack == 0` and H2N `<= 1.5 bb`).
    pub const ROOM_ALLIN_MARKED: u32 = 1 << 19;
}

/// Raw action emitted by a room parser before canonical enrichment.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawEvent {
    pub actor_seat: u8,
    pub street: Street,
    pub action: ActionKind,
    /// For Bet/Call/Post/Uncalled/Collect: chips added (or returned/collected).
    /// For Raise: if `is_raise_to` is true, this is the target total bet on the street (`raises to X`);
    /// if `is_raise_to` is false, this is the incremental chips added on this step.
    pub amount: Units,
    pub is_raise_to: bool,
    pub is_allin_marked: bool,
    /// For multi-board Collect (RIT / ClubGG 2x BOARD): `0..2`.
    pub board_idx: u8,
    /// Optional action think time in milliseconds (e.g. ClubGG seconds * 1000).
    pub time_ms: u32,
    pub synthesized: bool,
}

impl RawEvent {
    pub fn simple(actor_seat: u8, street: Street, action: ActionKind, amount: Units) -> Self {
        Self {
            actor_seat,
            street,
            action,
            amount,
            is_raise_to: false,
            is_allin_marked: false,
            board_idx: 0,
            time_ms: 0,
            synthesized: false,
        }
    }
}

/// Exact integer sizing ratio in basis points (`10_000 = 100.00%`, `5_500 = 55.00%`).
/// Eliminates float drift on sizing bucket boundaries like `55.00000000000001`.
#[inline]
pub fn ratio_bp(numerator: Units, denominator: Units) -> Option<i64> {
    if denominator <= 0 {
        return None;
    }
    let num = (numerator as i128).checked_mul(10_000)?;
    Some((num / (denominator as i128)) as i64)
}

/// Four canonical sizing bases for an EventV2 decision (all exact integers in basis points `10_000 = 100%`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SizingBases {
    /// H2N `AmountToPot`: effective_amount / pot_before (in bp).
    pub to_pot_bp: i64,
    /// H2N `AmountToInitialPot`: effective_amount / street_initial_pot (in bp).
    pub to_initial_pot_bp: i64,
    /// H2N `AmountToPrevAction` / raise multiple: total_street_bet / prev_bet_level (in bp, `25_000 = 2.5x`).
    pub to_prev_action_bp: i64,
    /// PokerLens `pot_pct`: raise_increment / pot_after_call (in bp).
    pub pl_pot_pct_bp: i64,
    /// Amount in big blinds (in hundredths of BB, `250 = 2.50 bb`).
    pub to_bb_cents: i64,
}
