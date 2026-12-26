use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

/// Fixed-point monetary/chip unit scale: `1.0000 = 10_000` units.
/// Eliminates all float rounding errors on cents (`$0.01 = 100`), half-cents (`$0.005 = 50`),
/// fractional chips, splits, and exact sizing bucket boundaries `[lo, hi)`.
pub const UNIT_SCALE: i64 = 10_000;

/// Exact integer amount in `1/10_000` of a base currency unit / chip.
pub type Units = i64;

#[inline]
pub fn units_from_f64(v: f64) -> Units {
    (v * (UNIT_SCALE as f64)).round() as i64
}

#[inline]
pub fn units_to_f64(u: Units) -> f64 {
    (u as f64) / (UNIT_SCALE as f64)
}

/// Exact integer parsing of decimal string like `"1,234.50"`, `"$0.25"`, `"₮12.5"`, `"R$55"`, `"C$22"`.
/// Strips thousands commas, currency prefixes/symbols (`$`, `€`, `£`, `¥`, `₮`, `₽`, `R$`, `C$`),
/// UTF-8 mojibake (`Â¥`, `â‚¬`, `Â£`), and whitespace.
pub fn parse_units(raw: &str) -> Option<Units> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized: std::borrow::Cow<'_, str> =
        if trimmed.contains('Â') || trimmed.contains('â') {
            std::borrow::Cow::Owned(
                trimmed
                    .replace("â‚¬", "€")
                    .replace("Â¥", "¥")
                    .replace("Â£", "£"),
            )
        } else {
            std::borrow::Cow::Borrowed(trimmed)
        };
    let mut s = normalized.as_ref();
    let mut neg = false;
    let mut saw_sign = false;
    if let Some(rest) = s.strip_prefix('-') {
        neg = true;
        saw_sign = true;
        s = rest.trim_start();
    } else if let Some(rest) = s.strip_prefix('+') {
        saw_sign = true;
        s = rest.trim_start();
    }
    let mut saw_leading_currency = false;
    for prefix in ["US$", "CA$", "AU$", "NZ$", "R$", "C$"] {
        if s.len() > prefix.len()
            && s.get(..prefix.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
        {
            s = &s[prefix.len()..];
            saw_leading_currency = true;
            break;
        }
    }

    // European decimal comma support (`9,50€` -> 9.50, `10,5€` -> 10.50):
    // when there is NO '.' and exactly one ',' followed by 1..=2 digits (and >=1 digits before it),
    // interpret ',' as a decimal separator rather than a thousands separator (`1,500`).
    let comma_is_decimal = {
        let mut n_dots = 0usize;
        let mut n_commas = 0usize;
        let mut digits_before_comma = 0usize;
        let mut digits_after_comma = 0usize;
        for ch in s.chars() {
            match ch {
                '.' => n_dots += 1,
                ',' => n_commas += 1,
                '0'..='9' => {
                    if n_commas == 0 {
                        digits_before_comma += 1;
                    } else {
                        digits_after_comma += 1;
                    }
                }
                _ => {}
            }
        }
        n_dots == 0
            && n_commas == 1
            && digits_before_comma >= 1
            && (digits_after_comma == 1 || digits_after_comma == 2)
    };

    let mut int_part: i64 = 0;
    let mut frac_part: i64 = 0;
    let mut frac_digits: u32 = 0;
    let mut in_frac = false;
    let mut saw_digit = false;
    let mut saw_trailing_currency = false;
    let mut saw_frac_space = false;
    let mut pending_int_space = false;
    let mut digits_since_int_space: usize = 0;
    let mut pending_int_comma = false;
    let mut digits_since_int_comma: usize = 0;
    let mut saw_thousands_comma = false;
    let mut first_group_digits: usize = 0;
    let mut first_digit_was_zero = false;
    let mut saw_first_thousands = false;

    for ch in s.chars() {
        match ch {
            '-' if !saw_digit && !saw_sign && !in_frac => {
                neg = true;
                saw_sign = true;
            }
            '+' if !saw_digit && !saw_sign && !in_frac => {
                saw_sign = true;
            }
            '0'..='9' => {
                if saw_trailing_currency || saw_frac_space {
                    return None;
                }
                if pending_int_space {
                    if saw_thousands_comma {
                        return None;
                    }
                    if !saw_first_thousands {
                        if !(1..=3).contains(&first_group_digits) || first_digit_was_zero {
                            return None;
                        }
                        saw_first_thousands = true;
                    }
                    digits_since_int_space += 1;
                    if digits_since_int_space > 3 {
                        return None;
                    }
                } else if !in_frac && !saw_first_thousands {
                    if !saw_digit {
                        first_digit_was_zero = ch == '0';
                    }
                    first_group_digits += 1;
                }
                saw_digit = true;
                if pending_int_comma {
                    digits_since_int_comma += 1;
                    if digits_since_int_comma > 3 {
                        return None;
                    }
                }
                let d = (ch as u8 - b'0') as i64;
                if in_frac {
                    if frac_digits < 4 {
                        frac_part = frac_part * 10 + d;
                        frac_digits += 1;
                    } else if frac_digits == 4 {
                        // Round half up on 5th decimal digit
                        if d >= 5 {
                            frac_part += 1;
                        }
                        frac_digits += 1;
                    }
                } else {
                    int_part = int_part.checked_mul(10)?.checked_add(d)?;
                }
            }
            '.' => {
                if in_frac || saw_trailing_currency || saw_frac_space {
                    return None;
                }
                if pending_int_space && digits_since_int_space != 3 {
                    return None;
                }
                if pending_int_comma && digits_since_int_comma != 3 {
                    return None;
                }
                pending_int_space = false;
                digits_since_int_space = 0;
                pending_int_comma = false;
                digits_since_int_comma = 0;
                in_frac = true;
            }
            ',' if comma_is_decimal => {
                if in_frac || saw_trailing_currency || saw_frac_space {
                    return None;
                }
                if pending_int_space && digits_since_int_space != 3 {
                    return None;
                }
                if pending_int_comma && digits_since_int_comma != 3 {
                    return None;
                }
                pending_int_space = false;
                digits_since_int_space = 0;
                pending_int_comma = false;
                digits_since_int_comma = 0;
                in_frac = true;
            }
            ',' => {
                if !saw_digit
                    || in_frac
                    || saw_trailing_currency
                    || pending_int_space
                    || saw_frac_space
                    || (pending_int_comma && digits_since_int_comma != 3)
                {
                    return None;
                }
                if !saw_first_thousands {
                    if !(1..=3).contains(&first_group_digits) || first_digit_was_zero {
                        return None;
                    }
                    saw_first_thousands = true;
                }
                pending_int_comma = true;
                digits_since_int_comma = 0;
                saw_thousands_comma = true;
            }
            '$' | '€' | '£' | '¥' | '₮' | '₽' => {
                if saw_trailing_currency {
                    return None;
                }
                if !saw_digit {
                    if saw_leading_currency || in_frac {
                        return None;
                    }
                    saw_leading_currency = true;
                } else {
                    if saw_leading_currency {
                        return None;
                    }
                    if pending_int_space && digits_since_int_space != 0 && digits_since_int_space != 3 {
                        return None;
                    }
                    if pending_int_comma && digits_since_int_comma != 3 {
                        return None;
                    }
                    pending_int_space = false;
                    digits_since_int_space = 0;
                    pending_int_comma = false;
                    digits_since_int_comma = 0;
                    saw_trailing_currency = true;
                }
            }
            ' ' | '\u{00a0}' => {
                if !saw_digit || saw_trailing_currency {
                    // Leading space or trailing space after trailing currency
                } else if in_frac {
                    saw_frac_space = true;
                } else {
                    if pending_int_comma && digits_since_int_comma != 3 {
                        return None;
                    }
                    pending_int_comma = false;
                    digits_since_int_comma = 0;
                    if pending_int_space && digits_since_int_space != 0 && digits_since_int_space != 3 {
                        return None;
                    }
                    pending_int_space = true;
                    digits_since_int_space = 0;
                }
            }
            _ => return None,
        }
    }
    if pending_int_space && digits_since_int_space != 0 && digits_since_int_space != 3 {
        return None;
    }
    if pending_int_comma && digits_since_int_comma != 3 {
        return None;
    }
    if !saw_digit {
        return None;
    }
    while frac_digits < 4 {
        frac_part *= 10;
        frac_digits += 1;
    }
    let total = int_part.checked_mul(UNIT_SCALE)?.checked_add(frac_part)?;
    Some(if neg { -total } else { total })
}

#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
pub enum Room {
    Unknown = 0,
    Poker888 = 1,
    CoinPoker = 2,
    PokerStars = 3,
    GGPoker = 4,
    Wpn = 5,
    Winamax = 6,
    IPoker = 7,
    WptGlobal = 8,
    Chico = 9,
    ClubGG = 10,
    Suprema = 11,
    ClawPoker = 12,
    PartyPoker = 13,
    PPPoker = 14,
    Pokerdom = 15,
    XPoker = 16,
    VBet = 17,
}

impl Room {
    pub const MAX_VALID_ID: u8 = 17;

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Poker888 => "888poker",
            Self::CoinPoker => "coinpoker",
            Self::PokerStars => "pokerstars",
            Self::GGPoker => "ggpoker",
            Self::Wpn => "wpn",
            Self::Winamax => "winamax",
            Self::IPoker => "ipoker",
            Self::WptGlobal => "wpt",
            Self::Chico => "chico",
            Self::ClubGG => "clubgg",
            Self::Suprema => "suprema",
            Self::ClawPoker => "clawpoker",
            Self::PartyPoker => "partypoker",
            Self::PPPoker => "pppoker",
            Self::Pokerdom => "pokerdom",
            Self::XPoker => "xpoker",
            Self::VBet => "vbet",
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Poker888,
            2 => Self::CoinPoker,
            3 => Self::PokerStars,
            4 => Self::GGPoker,
            5 => Self::Wpn,
            6 => Self::Winamax,
            7 => Self::IPoker,
            8 => Self::WptGlobal,
            9 => Self::Chico,
            10 => Self::ClubGG,
            11 => Self::Suprema,
            12 => Self::ClawPoker,
            13 => Self::PartyPoker,
            14 => Self::PPPoker,
            15 => Self::Pokerdom,
            16 => Self::XPoker,
            17 => Self::VBet,
            _ => Self::Unknown,
        }
    }
}

#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
pub enum GameType {
    Nlh = 0,
    Plo4 = 1,
    Plo5 = 2,
    Plo6 = 3,
    ShortDeck = 4,
}

impl GameType {
    pub const fn hole_card_count(self) -> u8 {
        match self {
            Self::Nlh | Self::ShortDeck => 2,
            Self::Plo4 => 4,
            Self::Plo5 => 5,
            Self::Plo6 => 6,
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Plo4,
            2 => Self::Plo5,
            3 => Self::Plo6,
            4 => Self::ShortDeck,
            _ => Self::Nlh,
        }
    }
}

#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
pub enum GameFormat {
    Cash = 0,
    Mtt = 1,
    Pko = 2,
    MysteryBounty = 3,
    BlastSpin = 4,
    Sng = 5,
    SnapZoom = 6,
    AllInOrFold = 7,
    Satellite = 8,
    Flipout = 9,
    BattleRoyale = 10,
    RocketDash = 11,
}

impl GameFormat {
    pub const fn is_tournament(self) -> bool {
        matches!(
            self,
            Self::Mtt
                | Self::Pko
                | Self::MysteryBounty
                | Self::BlastSpin
                | Self::Sng
                | Self::Satellite
                | Self::Flipout
                | Self::BattleRoyale
                | Self::RocketDash
        )
    }

    pub const fn is_mtt_family(self) -> bool {
        matches!(self, Self::Mtt | Self::Pko | Self::MysteryBounty)
    }

    /// Strict chip conservation / pot rounding tolerance (`Units`):
    /// - Cash / SnapZoom / cash AoF: at most 1 cent (`100` units) for odd-cent split rounding.
    /// - Chip tournaments / Spins: at most 1 tournament chip (`UNIT_SCALE`), capped at 1% BB on tiny blinds.
    pub const fn chip_tolerance(self, bb_units: Units) -> Units {
        if self.is_tournament() {
            let pct = bb_units / 100;
            let cap = if pct < UNIT_SCALE { pct } else { UNIT_SCALE };
            if cap > 100 { cap } else { 100 }
        } else {
            100
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Mtt,
            2 => Self::Pko,
            3 => Self::MysteryBounty,
            4 => Self::BlastSpin,
            5 => Self::Sng,
            6 => Self::SnapZoom,
            7 => Self::AllInOrFold,
            8 => Self::Satellite,
            9 => Self::Flipout,
            10 => Self::BattleRoyale,
            11 => Self::RocketDash,
            _ => Self::Cash,
        }
    }
}

/// Canonical Mystery Bounty tournament phase relative to the first bounty elimination payout.
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MysteryBountyPhase {
    PreBounty = 1,
    Active = 2,
}

impl MysteryBountyPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreBounty => "pre_bounty",
            Self::Active => "active",
        }
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::PreBounty),
            2 => Some(Self::Active),
            _ => None,
        }
    }
}

/// Canonical Battle Royale stage derived from table geometry (`table_max`).
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BattleRoyaleStage {
    Rush = 1,
    Flipout = 2,
    MysteryFt = 3,
}

impl BattleRoyaleStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rush => "rush",
            Self::Flipout => "flipout",
            Self::MysteryFt => "mystery_ft",
        }
    }

    pub const fn bit(self) -> u8 {
        1u8 << (self as u8)
    }

    pub const fn has_bounty(self) -> bool {
        matches!(self, Self::MysteryFt)
    }

    pub const fn from_table_max(table_max: u8) -> Self {
        if table_max >= 6 {
            Self::MysteryFt
        } else if table_max == 5 {
            Self::Rush
        } else {
            Self::Flipout
        }
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Rush),
            2 => Some(Self::Flipout),
            3 => Some(Self::MysteryFt),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
pub enum Currency {
    #[serde(alias = "chips", alias = "CHIPS")]
    Chips = 0,
    #[serde(alias = "usd", alias = "USD", alias = "$", alias = "us$", alias = "US$")]
    Usd = 1,
    #[serde(alias = "eur", alias = "EUR", alias = "€")]
    Eur = 2,
    #[serde(alias = "gbp", alias = "GBP", alias = "£")]
    Gbp = 3,
    #[serde(alias = "usdt", alias = "USDT", alias = "cpcc", alias = "CPCC", alias = "₮")]
    Usdt = 4,
    #[serde(alias = "cny", alias = "CNY", alias = "rmb", alias = "RMB", alias = "¥", alias = "￥")]
    Cny = 5,
    #[serde(alias = "cad", alias = "CAD", alias = "c$", alias = "C$", alias = "ca$", alias = "CA$")]
    Cad = 6,
    #[serde(alias = "brl", alias = "BRL", alias = "r$", alias = "R$")]
    Brl = 7,
    #[serde(alias = "rub", alias = "RUB", alias = "rur", alias = "RUR", alias = "₽")]
    Rub = 8,
    #[serde(alias = "other", alias = "OTHER")]
    Other = 255,
}

impl Default for Currency {
    fn default() -> Self {
        Self::Chips
    }
}

impl Currency {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Usd,
            2 => Self::Eur,
            3 => Self::Gbp,
            4 => Self::Usdt,
            5 => Self::Cny,
            6 => Self::Cad,
            7 => Self::Brl,
            8 => Self::Rub,
            255 => Self::Other,
            _ => Self::Chips,
        }
    }

    #[inline]
    pub const fn mask_bit(self) -> u16 {
        match self {
            Self::Other => 1u16 << 15,
            _ => 1u16 << ((self as u8) & 15),
        }
    }

    pub fn from_str_ci(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "chips" => Some(Self::Chips),
            "usd" | "$" | "us$" => Some(Self::Usd),
            "eur" | "€" => Some(Self::Eur),
            "gbp" | "£" => Some(Self::Gbp),
            "usdt" | "cpcc" | "₮" => Some(Self::Usdt),
            "cny" | "rmb" | "¥" | "￥" => Some(Self::Cny),
            "cad" | "c$" | "ca$" => Some(Self::Cad),
            "brl" | "r$" => Some(Self::Brl),
            "rub" | "rur" | "₽" => Some(Self::Rub),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    /// Approximate USD-equivalent conversion in cents used by the default USD buy-in filter
    /// so CNY (`¥800 ≈ $111`), EUR (`€100 ≈ $108`), GBP, RUB, etc. never compare 1:1 by raw nominal.
    #[inline]
    pub const fn buyin_to_usd_cents(self, amount_cents: i32) -> i32 {
        let v = amount_cents as i64;
        match self {
            Self::Usd | Self::Usdt | Self::Chips | Self::Other => amount_cents,
            Self::Eur => ((v * 108 + 50) / 100) as i32,
            Self::Gbp => ((v * 127 + 50) / 100) as i32,
            Self::Cny => ((v * 100 + 360) / 720) as i32,
            Self::Cad => ((v * 73 + 50) / 100) as i32,
            Self::Brl => ((v * 18 + 50) / 100) as i32,
            Self::Rub => ((v * 100 + 4750) / 9500) as i32,
        }
    }
}

/// Deterministic canonical hand deduplication key hash from `(room, normalized_room_hand_id)`.
/// Normalizes CoinPoker H2N4 `9900`-prefixed IDs and whitespace so duplicates across sources collide cleanly.
pub fn compute_hand_dedup_key(room: Room, room_hand_id: &str) -> u64 {
    let trimmed = room_hand_id.trim();
    let norm = if room == Room::CoinPoker && trimmed.len() > 8 && trimmed.starts_with("9900") {
        &trimmed[4..]
    } else {
        trimmed
    };
    let mut buf = Vec::with_capacity(norm.len() + 2);
    buf.push(room as u8);
    buf.push(b':');
    buf.extend_from_slice(norm.as_bytes());
    xxh3_64(&buf)
}
