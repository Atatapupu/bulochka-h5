use crate::card::{BoardSet, HoleCards};
use crate::event::RawEvent;
use crate::room::{Currency, GameFormat, GameType, Room, Units};
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

/// Deterministic 64-bit hash identifying a tournament within a room (`0` when absent/empty).
/// Computed as `xxh3_64([room as u8, b':', trimmed_tid...])` with `0` remapped to `1`.
/// Uses a zero-allocation 128-byte stack buffer for all standard tournament IDs.
#[inline]
pub fn compute_tournament_hash(room: Room, tournament_id: &str) -> u64 {
    let tid = tournament_id.trim();
    if tid.is_empty() {
        return 0;
    }
    let bytes = tid.as_bytes();
    let total = bytes.len() + 2;
    let h = if total <= 128 {
        let mut stack_buf = [0u8; 128];
        stack_buf[0] = room as u8;
        stack_buf[1] = b':';
        stack_buf[2..total].copy_from_slice(bytes);
        xxh3_64(&stack_buf[..total])
    } else {
        let mut buf = Vec::with_capacity(total);
        buf.push(room as u8);
        buf.push(b':');
        buf.extend_from_slice(bytes);
        xxh3_64(&buf)
    };
    if h == 0 { 1 } else { h }
}

/// Tournament ID of a Winamax hand: the number in the table title (`AFTER WORK(512034707)#0001`),
/// or else the tournament half of the HandId.
///
/// The parser, the hand detail and the hash backfill share this one rule, so all three agree on
/// the tournament of a hand. A cash HandId looks the same: call it for tournament hands only.
pub fn winamax_tournament_id(table_name: &str, hand_id: &str) -> Option<String> {
    // Scan `(...)` groups from right to left for the first purely numeric one, skipping
    // `(6-max)` / `(KO)`.
    let mut end = table_name.len();
    while let Some(open) = table_name[..end].rfind('(') {
        let after = &table_name[open + 1..end];
        if let Some(close) = after.find(')') {
            let id = after[..close].trim();
            if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                return Some(id.to_owned());
            }
        }
        end = open;
    }

    // `tournament_id << 32 | (table + 1)`: the whole number differs between tables of one
    // tournament, its upper half does not. When the lower half cannot be a table number the
    // segment is not packed that way and stays whole.
    const MAX_TABLES: u64 = 1_000_000;
    let first = hand_id.split('-').next().filter(|s| !s.is_empty())?;
    let packed = first.parse::<u64>().unwrap_or(0);
    let (tournament, table) = (packed >> 32, packed & 0xFFFF_FFFF);
    Some(if tournament > 0 && (1..=MAX_TABLES).contains(&table) {
        tournament.to_string()
    } else {
        first.to_owned()
    })
}

/// GG hides opponents behind a 32-bit hash in lowercase hex, without leading zeros: `a1b2c3d4`,
/// sometimes only five, six or seven digits in real PokerCraft exports.
pub fn is_gg_hidden_id(player_name: &str) -> bool {
    (5..=8).contains(&player_name.len())
        && player_name
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
pub enum Position {
    Unknown = 0,
    Sb = 1,
    Bb = 2,
    Utg = 3,
    Utg1 = 4,
    Utg2 = 5,
    Lj = 6,
    Hj = 7,
    Co = 8,
    Btn = 9,
    // Note: bit 10 in `pd_stats::pos_bit` is reserved for `STRADDLE_POS_BIT`.
    Ep = 11,
}

impl Position {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Sb,
            2 => Self::Bb,
            3 => Self::Utg,
            4 => Self::Utg1,
            5 => Self::Utg2,
            6 => Self::Lj,
            7 => Self::Hj,
            8 => Self::Co,
            9 => Self::Btn,
            11 => Self::Ep,
            _ => Self::Unknown,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "UNK",
            Self::Sb => "SB",
            Self::Bb => "BB",
            Self::Ep => "EP",
            Self::Utg => "EP1",
            Self::Utg1 => "EP2",
            Self::Utg2 => "MP",
            Self::Lj => "LJ",
            Self::Hj => "HJ",
            Self::Co => "CO",
            Self::Btn => "BTN",
        }
    }
}

/// Hand-level bitflags (`u32`).
pub mod hand_flags {
    pub const HAS_RIT: u32 = 1 << 0;
    pub const HAS_TWO_BOARDS: u32 = 1 << 1;
    pub const HAS_STRADDLE: u32 = 1 << 2;
    pub const HAS_BOMB_POT: u32 = 1 << 3;
    pub const HAS_PKO: u32 = 1 << 4;
    pub const HAS_EXPOSED_CARDS: u32 = 1 << 5;
    pub const HAS_DEAD_SB: u32 = 1 << 6;
    pub const IS_HU_TABLE: u32 = 1 << 7;
    pub const HAS_SPLASH: u32 = 1 << 8;
    pub const HAS_CASHOUT: u32 = 1 << 9;
    pub const HAS_ALLIN_EQUITY: u32 = 1 << 10;
    pub const FIXED_SHORT_BB: u32 = 1 << 11;
    pub const HAS_TIMINGS: u32 = 1 << 12;
    pub const BUYIN_KNOWN: u32 = 1 << 13;
    pub const ALLIN_EV_CONFLICTING_POT: u32 = 1 << 14;
    pub const ALLIN_EV_TOO_MANY_PLAYERS: u32 = 1 << 15;
    /// Set on hands where at least one bounty elimination payout line occurred (e.g. Mystery Bounty active phase).
    pub const HAS_BOUNTY_ELIM: u32 = 1 << 16;
}

#[inline]
fn contains_bytes_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.len() < needle_lower.len() {
        return false;
    }
    haystack
        .windows(needle_lower.len())
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

/// Returns `true` if a single hand-history line announces a bounty elimination award
/// (ignoring chat lines containing `" said, "`).
#[inline]
pub fn line_has_bounty_elim_award(line: &str) -> bool {
    if line.contains(" said, ") {
        return false;
    }
    let bytes = line.as_bytes();
    contains_bytes_ascii_ci(bytes, b"bounty for eliminating")
        && (contains_bytes_ascii_ci(bytes, b"wins ") || contains_bytes_ascii_ci(bytes, b"win "))
}

/// Fast whole-hand check for bounty elimination payout lines (exits on a single byte scan for >99% of hands).
#[inline]
pub fn raw_text_has_bounty_elim_award(raw: &str) -> bool {
    if !contains_bytes_ascii_ci(raw.as_bytes(), b"bounty for eliminating") {
        return false;
    }
    raw.lines().any(line_has_bounty_elim_award)
}

/// Seat/PlayerHand position & quick-filter bitflags (`u64`).
pub mod pf_flags {
    pub const VPIP: u64 = 1 << 0;
    pub const PFR: u64 = 1 << 1;
    pub const THREE_BET: u64 = 1 << 2;
    pub const THREE_BET_OPP: u64 = 1 << 3;
    pub const FOUR_BET: u64 = 1 << 4;
    pub const FOUR_BET_OPP: u64 = 1 << 5;
    pub const LIMP: u64 = 1 << 6;
    pub const LIMP_OPP: u64 = 1 << 7;
    pub const RFI: u64 = 1 << 8;
    pub const RFI_OPP: u64 = 1 << 9;
    pub const COLD_CALL: u64 = 1 << 10;
    pub const SQUEEZE: u64 = 1 << 11;
    pub const SAW_FLOP: u64 = 1 << 12;
    pub const SAW_TURN: u64 = 1 << 13;
    pub const SAW_RIVER: u64 = 1 << 14;
    pub const WENT_TO_SD: u64 = 1 << 15;
    pub const WON_AT_SD: u64 = 1 << 16;
    pub const LOST_AT_SD: u64 = 1 << 17;
    pub const WON_ANY_POT: u64 = 1 << 18;
    pub const WWSF_WON: u64 = 1 << 19;
    pub const BB_WALK: u64 = 1 << 20;
    pub const SB_ON_BTN: u64 = 1 << 21;
    pub const BB_ON_BTN: u64 = 1 << 22;
    pub const DEAD_SB_HAND: u64 = 1 << 23;
    pub const HU_TABLE: u64 = 1 << 24;
    pub const HAD_ALLIN: u64 = 1 << 25;
    pub const CBET_FLOP: u64 = 1 << 26;
    pub const CBET_FLOP_OPP: u64 = 1 << 27;
    pub const FOLD_TO_3BET: u64 = 1 << 28;
    pub const FOLD_TO_3BET_OPP: u64 = 1 << 29;
    pub const CALL_3BET: u64 = 1 << 30;
    pub const FOLD_TO_CBET_FLOP: u64 = 1 << 31;
    pub const FOLD_TO_CBET_FLOP_OPP: u64 = 1 << 32;
    pub const HAS_HOLE_CARDS: u64 = 1 << 33;
    pub const IS_HERO: u64 = 1 << 34;
    pub const POSTED_STRADDLE: u64 = 1 << 35;
    /// Set by FFI iterators when EV backfill overlays are still pending and numeric EV is redacted.
    pub const EV_PENDING: u64 = 1 << 36;
}

/// Sentinel stored in [`crate::PlayerHandRec::ev_net_units`] by FFI raw iterators when EV
/// backfill overlays are still pending (`R15-P2-02`).
pub const EV_NET_UNITS_PENDING: Units = i64::MIN;

/// Seat data emitted by a room parser.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawSeat {
    /// Physical seat number on the table (1..=10).
    pub seat_no: u8,
    pub player_name: String,
    pub starting_stack: Units,
    /// Optional PKO / Mystery bounty on this player (in currency units or chips).
    pub bounty: Units,
    pub hole_cards: HoleCards,
    pub is_hero: bool,
    pub is_sitting_out: bool,
    pub showed_hand: bool,
    pub mucked_hand: bool,
}

/// Normalized output of any room parser BEFORE central accounting verification & EventV2 enrichment.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawParsedHand {
    pub room: Room,
    pub room_hand_id: String,
    pub tournament_id: Option<String>,
    pub table_name: String,
    pub game_type: GameType,
    pub format: GameFormat,
    pub currency: Currency,
    pub table_max: u8,
    /// Physical seat number of the dealer button (`1..=10`, `0` if unknown).
    pub button_seat: u8,
    /// UTC epoch seconds (`0` if timestamp absent).
    pub timestamp_utc: i64,
    pub sb_units: Units,
    pub bb_units: Units,
    pub ante_units: Units,
    pub straddle_units: Units,
    /// Tournament buy-in + fee in currency cents (e.g. `$109` = `10900`).
    pub buyin_cents: i32,
    pub bounty_pool_cents: i32,
    #[serde(default)]
    pub buyin_currency: Currency,
    #[serde(default)]
    pub buyin_known: bool,
    pub tournament_level: i16,
    pub rake_units: Units,
    pub splash_fee_units: Units,
    pub splash_dropped_units: Units,
    pub jackpot_units: Units,
    pub cashout_fee_units: Units,
    pub total_pot_reported: Option<Units>,
    pub is_rit: bool,
    pub is_two_boards: bool,
    pub is_bomb_pot: bool,
    pub fixed_short_bb: bool,
    pub seats: Vec<RawSeat>,
    pub events: Vec<RawEvent>,
    pub boards: BoardSet,
    /// Original raw hand text slice (preserved verbatim for compressed raw block store & quarantine).
    pub raw_text: String,
}

/// Detailed accounting breakdown for a verified (or quarantined) hand.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HandAccounting {
    pub total_put_in: Units,
    pub total_returned: Units,
    pub total_collected: Units,
    pub rake_units: Units,
    pub splash_fee_units: Units,
    pub splash_dropped_units: Units,
    pub jackpot_units: Units,
    pub cashout_fee_units: Units,
    /// Optional per-layer net breakdown declared in summary when fees exist and layers match.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declared_net_layers: Vec<Units>,
    /// `total_put_in + splash_dropped - total_returned - total_collected - rake - splash_fee - jackpot - cashout_fee`.
    /// Must be `0` (or within tiny room rounding tolerance) for a clean hand.
    pub imbalance_units: Units,
}

/// Quarantine reason when a hand fails parsing or chip conservation invariants (never silently dropped!).
#[derive(Clone, Debug, Serialize, Deserialize, thiserror::Error)]
pub enum QuarantineReason {
    #[error("parse error: {0}")]
    ParseError(String),
    #[error("missing or zero big blind")]
    InvalidBigBlind,
    #[error("fewer than 2 active seats")]
    TooFewSeats,
    #[error("chip conservation failed: imbalance={imbalance_units} units (bb={bb_units})")]
    ChipImbalance {
        imbalance_units: Units,
        bb_units: Units,
    },
    #[error("negative stack or invalid action: {0}")]
    InvalidAction(String),
    #[error("duplicate card detected: {0}")]
    DuplicateCard(String),
}

#[cfg(test)]
mod tests {
    use super::is_gg_hidden_id;

    #[test]
    fn gg_hidden_ids_are_short_lowercase_hex() {
        for id in ["a1b2c3d4", "00000000", "2c3d4e5", "3d4e5f", "a1b2c"] {
            assert!(is_gg_hidden_id(id), "{id}");
        }
        for name in [
            "",
            "Hero",
            "NickA",
            "A1B2C3D4",
            "a1b2c3d4e",
            "beef",
            "a1b2c3dg",
        ] {
            assert!(!is_gg_hidden_id(name), "{name}");
        }
    }
}
