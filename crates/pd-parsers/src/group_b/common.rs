use crate::group_a::ps_common::{us_eastern_offset_secs, StreetProgression};
use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use pd_model::{
    parse_units, ActionKind, BoardSet, Card, Currency, GameFormat, GameType, HoleCards,
    QuarantineReason, RawEvent, RawParsedHand, RawSeat, Room, Street, Units, UNIT_SCALE,
};
use std::collections::HashMap;

/// Options customizing PokerStars / H2N4-dialect parsing for specific rooms.
#[derive(Copy, Clone, Debug, Default)]
pub struct PsLikeOptions {
    /// Normalize heads-up call of an all-in written as `raises X to Y` + `Uncalled bet` (Chico).
    pub normalize_hu_allin_raise: bool,
    /// When a hand lacks an `Uncalled bet` line, compute and emit it automatically if it balances the pot.
    pub infer_missing_uncalled: bool,
}

/// Extract the quoted table name from a `Table '...'` or `Table: '...'` line near the top of a hand.
pub fn extract_table_name(raw_hand: &str) -> Option<&str> {
    for line in raw_hand.lines().take(5) {
        let t = line.trim();
        let rest = t
            .strip_prefix("Table: '")
            .or_else(|| t.strip_prefix("Table '"));
        if let Some(after) = rest {
            if let Some(end) = after.find('\'') {
                return Some(&after[..end]);
            }
        }
    }
    None
}

/// Check if the table name starts with a specific room prefix (case-insensitive).
pub fn table_has_prefix(raw_hand: &str, prefix: &str) -> bool {
    extract_table_name(raw_hand)
        .map(|name| {
            name.as_bytes()
                .get(..prefix.len())
                .is_some_and(|b| b.eq_ignore_ascii_case(prefix.as_bytes()))
        })
        .unwrap_or(false)
}

/// Detect currency from symbol or ISO code inside a header/amount fragment.
pub fn detect_currency(s: &str, is_tournament: bool) -> Currency {
    if is_tournament {
        return Currency::Chips;
    }
    if s.contains('₮') || s.contains("USDT") || s.contains("CPCC") {
        Currency::Usdt
    } else if s.contains('€') || s.contains("EUR") {
        Currency::Eur
    } else if s.contains('£') || s.contains("GBP") {
        Currency::Gbp
    } else if s.contains('¥') || s.contains("CNY") || s.contains("RMB") {
        Currency::Cny
    } else if s.contains("CAD") || s.contains("C$") {
        Currency::Cad
    } else if s.contains("BRL") || s.contains("R$") {
        Currency::Brl
    } else if s.contains('$') || s.contains("USD") {
        Currency::Usd
    } else if has_unlisted_currency_marker(s) {
        // Explicit marker we have no variant for: do not claim USD.
        Currency::Other
    } else {
        Currency::Usd
    }
}

/// `true` when `s` has the ruble sign or an upper-case unlisted ISO code in currency context
/// (standalone currency string, or adjacent to a numeric/stakes token outside `'...'` table names).
fn has_unlisted_currency_marker(s: &str) -> bool {
    if s.contains('₽') {
        return true;
    }
    let is_unlisted_iso = |tok: &str| {
        matches!(
            tok,
            "RUB" | "SEK" | "NOK" | "DKK" | "PLN" | "CHF" | "CZK" | "HUF" | "RON" | "BGN" | "UAH"
                | "KZT" | "INR" | "JPY" | "KRW" | "AUD" | "NZD" | "MXN" | "HKD" | "SGD" | "ZAR"
        )
    };
    let trimmed = s.trim();
    if is_unlisted_iso(trimmed) {
        return true;
    }
    let is_numeric_amount_token = |raw_tok: &str| -> bool {
        let stripped = raw_tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ':' | '-'));
        !stripped.is_empty()
            && stripped.chars().any(|c| c.is_ascii_digit())
            && stripped
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '/'))
    };

    // Mask single-quoted `'...'` substrings so table names like `Table 'RON'` are skipped,
    // without treating contractions like `Hold'em` as opening quotes.
    let mut unquoted = String::with_capacity(s.len());
    let mut in_single_quote = false;
    let chars: Vec<char> = s.chars().collect();
    for i in 0..chars.len() {
        let ch = chars[i];
        if ch == '\'' {
            let prev_alnum = i > 0 && chars[i - 1].is_alphanumeric();
            let next_alnum = i + 1 < chars.len() && chars[i + 1].is_alphanumeric();
            if in_single_quote {
                if !next_alnum {
                    in_single_quote = false;
                }
                unquoted.push(' ');
            } else if !prev_alnum {
                let has_closing = (i + 1..chars.len()).any(|j| {
                    chars[j] == '\'' && (j + 1 == chars.len() || !chars[j + 1].is_alphanumeric())
                });
                if has_closing {
                    in_single_quote = true;
                }
                unquoted.push(' ');
            } else {
                unquoted.push(ch);
            }
        } else if in_single_quote {
            unquoted.push(' ');
        } else {
            unquoted.push(ch);
        }
    }

    let words: Vec<&str> = unquoted.split_whitespace().collect();
    for (idx, &w) in words.iter().enumerate() {
        let clean = w.trim_matches(|c: char| !c.is_ascii_alphabetic());
        if clean.is_empty() || !is_unlisted_iso(clean) {
            continue;
        }
        // Attached digits directly inside the same whitespace token (e.g. `100SEK`, `RUB50/100`)
        let raw_clean = w.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ':'));
        if raw_clean.len() > clean.len()
            && raw_clean
                .chars()
                .any(|c| c.is_ascii_digit())
        {
            return true;
        }
        let prev_is_amt = idx > 0 && is_numeric_amount_token(words[idx - 1]);
        let next_is_amt = idx + 1 < words.len() && is_numeric_amount_token(words[idx + 1]);
        if prev_is_amt || next_is_amt {
            return true;
        }
    }
    false
}

/// Detect game type from header text.
pub fn detect_game_type(s: &str) -> GameType {
    let lo = s.to_ascii_lowercase();
    if lo.contains("6 card omaha")
        || lo.contains("6-card omaha")
        || lo.contains("plo6")
        || lo.contains("omaha 6")
    {
        GameType::Plo6
    } else if lo.contains("5 card omaha")
        || lo.contains("5-card omaha")
        || lo.contains("plo5")
        || lo.contains("omaha 5")
    {
        GameType::Plo5
    } else if lo.contains("omaha") || crate::group_a::ps_common::contains_plo_word(&lo) {
        GameType::Plo4
    } else if lo.contains("short deck") || has_six_plus_marker(&lo) || lo.contains("six plus") {
        GameType::ShortDeck
    } else {
        GameType::Nlh
    }
}

/// True when `6+` stands as a game marker ("6+ Hold'em") and not inside a buy-in
/// such as "$16+$1.60" or "6+0.60", where a digit or a currency sign touches it.
fn has_six_plus_marker(lo: &str) -> bool {
    let is_money = |c: char| c.is_ascii_digit() || matches!(c, '$' | '\u{20ac}' | '\u{a3}' | '\u{a5}');
    let mut from = 0;
    while let Some(pos) = lo[from..].find("6+") {
        let at = from + pos;
        let before = lo[..at].chars().next_back();
        let after = lo[at + 2..].chars().next();
        if !before.is_some_and(is_money) && !after.is_some_and(is_money) {
            return true;
        }
        from = at + 2;
    }
    false
}

/// Parse Roman numeral or signed integer tournament level.
pub fn parse_level(tok: &str) -> i16 {
    let s = tok.trim().trim_end_matches(':');
    if s.is_empty() {
        return 0;
    }
    if let Ok(v) = s.parse::<i16>() {
        return v;
    }
    // Roman numeral parser
    let mut total: i32 = 0;
    let mut prev: i32 = 0;
    for ch in s.chars().rev() {
        let val = match ch.to_ascii_uppercase() {
            'I' => 1,
            'V' => 5,
            'X' => 10,
            'L' => 50,
            'C' => 100,
            'D' => 500,
            'M' => 1000,
            _ => return 0,
        };
        if val < prev {
            total -= val;
        } else {
            total += val;
            prev = val;
        }
    }
    total.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Parse table max (`6-max`, `8-max`, `9-max`, etc.) from a table line.
pub fn parse_table_max(line: &str) -> Option<u8> {
    let idx = line.find("-max")?;
    let before = &line[..idx];
    let start = before
        .rfind(|c: char| !c.is_ascii_digit())
        .map(|i| i + 1)
        .unwrap_or(0);
    before[start..].parse::<u8>().ok()
}

/// Parse `Seat #N is the button` (or `Seat #N is the dealer`).
pub fn parse_button_seat(line: &str) -> Option<u8> {
    let pos = line.find("Seat #")?;
    let rest = &line[pos + 6..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<u8>().ok()
}

/// Parse UTC epoch timestamp from strings containing `YYYY/MM/DD H:MM:SS [TZ]` or `YYYY-MM-DD H:MM:SS [TZ]`.
pub fn parse_timestamp_utc(s: &str) -> i64 {
    let bytes = s.as_bytes();
    let len = bytes.len();
    for i in 0..len {
        if i + 15 > len {
            break;
        }
        // Look for 4 ASCII digits followed by '/' or '-' and a month digit
        if !(bytes[i].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit()
            && (bytes[i + 4] == b'/' || bytes[i + 4] == b'-')
            && bytes[i + 5].is_ascii_digit())
        {
            continue;
        }
        let sep = bytes[i + 4] as char;
        let rest = &s[i..];
        let mut parts = rest.split_whitespace();
        let Some(date_tok) = parts.next() else {
            continue;
        };
        let Some(time_tok) = parts.next() else {
            continue;
        };
        let tz_tok = parts.next().unwrap_or("UTC");
        let mut dparts = date_tok.split(sep);
        let (Some(y_s), Some(m_s), Some(d_s), None) =
            (dparts.next(), dparts.next(), dparts.next(), dparts.next())
        else {
            continue;
        };
        let (Ok(y), Ok(m), Ok(d)) = (
            y_s.parse::<i32>(),
            m_s.parse::<u32>(),
            d_s.parse::<u32>(),
        ) else {
            continue;
        };
        let mut tparts = time_tok.trim_end_matches(']').split(':');
        let (Some(hh_s), Some(mm_s)) = (tparts.next(), tparts.next()) else {
            continue;
        };
        let (Ok(hh), Ok(mm)) = (hh_s.parse::<u32>(), mm_s.parse::<u32>()) else {
            continue;
        };
        let ss = tparts
            .next()
            .and_then(|x| x.parse::<u32>().ok())
            .unwrap_or(0);
        let Some(date) = NaiveDate::from_ymd_opt(y, m, d) else {
            continue;
        };
        let Some(time) = NaiveTime::from_hms_opt(hh, mm, ss) else {
            continue;
        };
        let dt = NaiveDateTime::new(date, time);
        let tz_offset_secs = tz_offset_seconds(tz_tok, y, m, d, hh);
        return dt.and_utc().timestamp() - tz_offset_secs;
    }
    0
}

fn tz_offset_seconds(tz: &str, year: i32, month: u32, day: u32, hour: u32) -> i64 {
    let clean = tz.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '+' && c != '-');
    match clean.to_ascii_uppercase().as_str() {
        "UTC" | "GMT" | "Z" | "WET" => 0,
        // Bare US labels follow DST; the switch happens at 02:00 local in every US zone,
        // so the Eastern rule applied to the local time gives the zone's DST flag.
        "ET" => us_eastern_offset_secs(year, month, day, hour),
        "CT" => us_eastern_offset_secs(year, month, day, hour) - 3600,
        "MT" => us_eastern_offset_secs(year, month, day, hour) - 2 * 3600,
        "PT" => us_eastern_offset_secs(year, month, day, hour) - 3 * 3600,
        "EST" => -5 * 3600,
        "EDT" => -4 * 3600,
        "CST" => -6 * 3600,
        "CDT" => -5 * 3600,
        "MST" => -7 * 3600,
        "MDT" => -6 * 3600,
        "PST" => -8 * 3600,
        "PDT" => -7 * 3600,
        "CET" | "WEST" | "BST" => 3600,
        "CEST" => 2 * 3600,
        "MSK" | "EEST" => 3 * 3600,
        "EET" => 2 * 3600,
        _ => {
            if let Some(sign) = clean.chars().next().filter(|&c| c == '+' || c == '-') {
                let digits = &clean[1..];
                if let Some((hh, mm)) = digits.split_once(':') {
                    if let (Ok(h), Ok(m)) = (hh.parse::<i64>(), mm.parse::<i64>()) {
                        if (0..=14).contains(&h) && (0..=59).contains(&m) {
                            let secs = h * 3600 + m * 60;
                            return if sign == '-' { -secs } else { secs };
                        }
                    }
                    return 0;
                }
                if digits.len() == 4 && digits.is_ascii() {
                    if let (Ok(h), Ok(m)) = (digits[..2].parse::<i64>(), digits[2..].parse::<i64>()) {
                        if (0..=14).contains(&h) && (0..=59).contains(&m) {
                            let secs = h * 3600 + m * 60;
                            return if sign == '-' { -secs } else { secs };
                        }
                    }
                    return 0;
                }
                if let Ok(h) = digits.parse::<i64>() {
                    if (0..=14).contains(&h) {
                        return if sign == '-' { -h * 3600 } else { h * 3600 };
                    }
                }
            }
            0
        }
    }
}

/// Parse `[Ah Kd 5c]` (or multiple bracket groups on one line) into cards.
pub fn parse_cards_in_brackets(s: &str) -> Vec<Card> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let Some(close) = after.find(']') else {
            break;
        };
        let inside = &after[..close];
        for tok in inside.split(|c: char| c.is_whitespace() || c == ',') {
            if !tok.is_empty() {
                if let Some(c) = Card::parse(tok) {
                    out.push(c);
                }
            }
        }
        rest = &after[close + 1..];
    }
    out
}

/// Parse buy-in and bounty pool in currency cents from a fragment like:
/// `$109+$9`, `18€ + 2€`, `€13.65 + €13.65 + €2.70`, `$20+$2 USD`, `$1,060 WPT ... - $220`.
/// Returns `(total_buyin_cents, bounty_pool_cents)`.
pub fn parse_buyin_cents(s: &str) -> (i32, i32) {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.to_ascii_lowercase().contains("freeroll") {
        return (0, 0);
    }
    // Look for explicit additive expression `A + B [+ C]` with currency symbols
    // First scan tokens separated by '+' if the whole segment looks like a buy-in expression
    let mut vals: Vec<i64> = Vec::new();
    // Extract first run of currency-tagged or '+'-joined amounts (ignoring "GTD" / "to $X")
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("gtd") {
        // Look for final `- $X` buyin like `$6,000 GTD - $109` or `$1,060 WPT ... - $220`
        if let Some(dash_pos) = trimmed.rfind(" - ") {
            let tail = trimmed[dash_pos + 3..].trim();
            if let Some(u) = extract_first_currency_units(tail) {
                return ((u / 100) as i32, 0);
            }
        }
        return (0, 0);
    }

    // Standard `A+B` or `A + B + C`
    if trimmed.contains('+') {
        let mut cur_vals = Vec::new();
        for part in trimmed.split('+') {
            let tok = part
                .trim()
                .split_whitespace()
                .next()
                .unwrap_or("");
            if let Some(u) = parse_units(tok) {
                if u >= 0 {
                    cur_vals.push(u / 100);
                }
            }
        }
        if cur_vals.len() >= 2 {
            vals = cur_vals;
        }
    }
    if vals.len() == 3 {
        // Usually prize + bounty + fee (or prize + fee + bounty): middle or matching-first is bounty
        let sum: i64 = vals.iter().sum();
        let bounty = if vals[0] == vals[1] {
            vals[1]
        } else if vals[0] == vals[2] {
            vals[2]
        } else {
            vals[1].min(vals[2])
        };
        return (sum as i32, bounty as i32);
    }
    if vals.len() == 2 {
        return ((vals[0] + vals[1]) as i32, 0);
    }
    if let Some(u) = extract_first_currency_units(trimmed) {
        return ((u / 100) as i32, 0);
    }
    (0, 0)
}

fn extract_first_currency_units(s: &str) -> Option<Units> {
    for tok in s.split_whitespace() {
        let has_cur = tok.contains('$')
            || tok.contains('€')
            || tok.contains('£')
            || tok.contains('¥')
            || tok.contains('₮');
        if has_cur {
            let cleaned = tok.trim_matches(|c: char| {
                !c.is_ascii_digit()
                    && c != '.'
                    && c != ','
                    && c != '$'
                    && c != '€'
                    && c != '£'
                    && c != '¥'
                    && c != '₮'
            });
            if let Some(u) = parse_units(cleaned) {
                if u >= 0 {
                    return Some(u);
                }
            }
        }
    }
    None
}

/// Returns `true` when `s` carries an explicit currency symbol or ISO currency code.
pub fn slice_has_currency_marker(s: &str) -> bool {
    if s.chars().any(|c| matches!(c, '$' | '€' | '£' | '¥' | '₮' | '₽')) {
        return true;
    }
    s.split(|c: char| !c.is_ascii_alphabetic()).any(|tok| {
        matches!(
            tok.to_ascii_uppercase().as_str(),
            "USD" | "EUR" | "GBP" | "CNY" | "RMB" | "CAD" | "BRL" | "USDT"
        )
    })
}

/// Parse blinds (and optional ante) from a parenthesized expression like
/// `($2.50/$5.00 USD)`, `(4000/8000 - Ante 960)`, `(25/100/200)`, `(1,500/3,000(350))`,
/// also returning the raw parenthesized slice so callers can inspect currency markers.
pub fn parse_blinds_paren_with_slice(s: &str) -> Option<(Units, Units, Units, &str)> {
    // Single O(L) stack pass: handles nested groups like `(1,500/3,000(350))` without
    // quadratic rescanning on unmatched `'('`.
    let mut best: Option<(Units, Units, Units, &str)> = None;
    let mut open_stack: Vec<usize> = Vec::with_capacity(8);
    for (idx, &b) in s.as_bytes().iter().enumerate() {
        if b == b'(' {
            open_stack.push(idx);
        } else if b == b')' {
            if let Some(start) = open_stack.pop() {
                let inner = &s[start + 1..idx];
                if inner.contains('/') {
                    if let Some((sb, bb, ante)) = parse_blinds_inner(inner) {
                        best = Some((sb, bb, ante, inner));
                    }
                }
            }
        }
    }
    best
}

/// Parse blinds (and optional ante) from a parenthesized expression like:
/// `($2.50/$5.00 USD)`, `(4000/8000 - Ante 960)`, `(25/100/200)`, `(1,500/3,000(350))`.
pub fn parse_blinds_paren(s: &str) -> Option<(Units, Units, Units)> {
    parse_blinds_paren_with_slice(s).map(|(sb, bb, ante, _)| (sb, bb, ante))
}

fn parse_blinds_inner(inner: &str) -> Option<(Units, Units, Units)> {
    // Handle `- Ante N` suffix
    let mut ante: Units = 0;
    let main_part = if let Some(pos) = inner.to_ascii_lowercase().find("ante") {
        let after_ante = inner[pos + 4..].trim();
        let tok = after_ante
            .split(|c: char| c.is_whitespace() || c == ')' || c == ',')
            .find(|t| !t.is_empty())
            .unwrap_or("");
        if let Some(a) = parse_units(tok) {
            ante = a;
        }
        inner[..pos].trim().trim_end_matches('-').trim()
    } else {
        inner.trim()
    };

    // Handle nested `(ante)` like `1,500/3,000(350)`
    let main_part = if let Some(open) = main_part.find('(') {
        if let Some(close) = main_part[open + 1..].find(')') {
            if let Some(a) = parse_units(&main_part[open + 1..open + 1 + close]) {
                ante = a;
            }
        }
        main_part[..open].trim()
    } else {
        main_part
    };

    // Strip trailing currency code (`USD`, `EUR`, `CNY`, etc.)
    let blinds_tok = main_part
        .split_whitespace()
        .find(|t| t.contains('/'))
        .unwrap_or(main_part);
    let parts: Vec<&str> = blinds_tok.split('/').collect();
    if parts.len() == 2 {
        let sb = parse_units(parts[0])?;
        let bb = parse_units(parts[1])?;
        if bb > 0 {
            return Some((sb, bb, ante));
        }
    } else if parts.len() == 3 {
        let a = parse_units(parts[0])?;
        let sb = parse_units(parts[1])?;
        let bb = parse_units(parts[2])?;
        if bb > 0 {
            return Some((sb, bb, a));
        }
    }
    None
}

/// Match a player name at the beginning of a line (longest name first) followed by a delimiter.
pub fn match_player_prefix<'a>(
    line: &'a str,
    names_by_len_desc: &[(String, u8)],
) -> Option<(u8, &'a str)> {
    for (name, seat_no) in names_by_len_desc {
        if let Some(rest) = line.strip_prefix(name.as_str()) {
            // Ensure boundary: next char is space, ':', or end of line
            if rest.is_empty()
                || rest.starts_with(' ')
                || rest.starts_with(':')
                || rest.starts_with('\t')
            {
                return Some((*seat_no, rest));
            }
        }
    }
    None
}

/// Proportionally deduct `deduct_total` from a list of `(event_index, gross_amount)` entries
/// using exact integer arithmetic (largest-remainder so the deductions sum to `deduct_total` exactly).
pub fn deduct_proportionally(entries: &mut [(usize, Units)], deduct_total: Units) {
    if deduct_total <= 0 || entries.is_empty() {
        return;
    }
    let gross_sum: i128 = entries.iter().map(|(_, a)| (*a).max(0) as i128).sum();
    if gross_sum <= 0 {
        return;
    }
    let ded = (deduct_total as i128).min(gross_sum);
    let mut shares: Vec<(usize, i128, i128)> = Vec::with_capacity(entries.len());
    let mut assigned: i128 = 0;
    for (i, &(_, amt)) in entries.iter().enumerate() {
        let a = amt.max(0) as i128;
        let num = ded * a;
        let q = num / gross_sum;
        let r = num % gross_sum;
        assigned += q;
        shares.push((i, q, r));
    }
    let mut rem = ded - assigned;
    // Distribute remaining units to largest remainders (tie-break by largest amount)
    shares.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| entries[b.0].1.cmp(&entries[a.0].1))
    });
    for s in &mut shares {
        if rem <= 0 {
            break;
        }
        if s.1 < entries[s.0].1 as i128 {
            s.1 += 1;
            rem -= 1;
        }
    }
    for (i, d, _) in shares {
        entries[i].1 = (entries[i].1 - d as Units).max(0);
    }
}

/// Parse any PokerStars / H2N4 / PlanetConverter-style hand text.
pub fn parse_ps_like_hand(
    raw_hand: &str,
    room: Room,
    opts: PsLikeOptions,
) -> Result<RawParsedHand, QuarantineReason> {
    let lines: Vec<&str> = raw_hand
        .trim_start_matches('\u{feff}')
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    let header = lines
        .iter()
        .copied()
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| QuarantineReason::ParseError("empty hand".into()))?;

    // Extract room_hand_id after `Hand #` or `Game #` (e.g. `PokerStars Game #01397251721`)
    let hand_id = extract_after_hash(header, "Hand #")
        .or_else(|| extract_after_hash(header, "Game #"))
        .ok_or_else(|| QuarantineReason::ParseError(format!("missing Hand # in header: {header}")))?;

    let tournament_id = extract_after_hash(header, "Tournament #");
    let is_tournament = tournament_id.is_some();
    let header_lo = header.to_ascii_lowercase();
    let format = if is_tournament {
        if header_lo.contains("mystery") {
            GameFormat::MysteryBounty
        } else if header_lo.contains("pko")
            || header_lo.contains("knockout")
            || header_lo.contains("bounty")
            || header_lo.contains(" ko ")
            || header_lo.ends_with(" ko")
        {
            GameFormat::Pko
        } else if header_lo.contains("spin") || header_lo.contains("blast") {
            GameFormat::BlastSpin
        } else if header_lo.contains("sit & go") || header_lo.contains("sit&go") || header_lo.contains("sng") {
            GameFormat::Sng
        } else {
            GameFormat::Mtt
        }
    } else if header_lo.contains("zoom") || header_lo.contains("snap") || header_lo.contains("fast") {
        GameFormat::SnapZoom
    } else {
        GameFormat::Cash
    };

    let game_type = detect_game_type(header);
    let currency = detect_currency(header, is_tournament);

    let (sb_units, bb_units, header_ante) = parse_blinds_paren(header)
        .ok_or(QuarantineReason::InvalidBigBlind)?;

    let tournament_level = if let Some(lpos) = header.find("Level ") {
        let after = header[lpos + 6..].trim_start();
        let tok = after
            .split(|c: char| c.is_whitespace() || c == '(')
            .next()
            .unwrap_or("");
        parse_level(tok)
    } else {
        0
    };

    let (mut buyin_cents, mut bounty_pool_cents) = (0i32, 0i32);
    if let Some(tpos) = header.find("Tournament #") {
        if let Some(comma) = header[tpos..].find(',') {
            let after_comma = &header[tpos + comma + 1..];
            let end_idx = after_comma
                .find("Hold'em")
                .or_else(|| after_comma.find("Holdem"))
                .or_else(|| after_comma.find("Omaha"))
                .or_else(|| after_comma.find(" - Level"))
                .unwrap_or(after_comma.len());
            let (bi, bp) = parse_buyin_cents(&after_comma[..end_idx]);
            buyin_cents = bi;
            bounty_pool_cents = bp;
        }
    }

    let timestamp_utc = parse_timestamp_utc(header);

    // Table line
    let mut table_name = String::new();
    let mut table_max: u8 = 0;
    let mut button_seat: u8 = 0;
    let mut seats: Vec<RawSeat> = Vec::new();
    let mut seat_map: HashMap<String, usize> = HashMap::new(); // trimmed name -> index in seats
    let mut raw_name_to_seat_no: Vec<(String, u8)> = Vec::new();
    let mut active_in_hand: Vec<bool> = Vec::new();

    let mut body_start = 1usize;
    let mut saw_table = false;
    for (idx, &raw_line) in lines.iter().enumerate().skip(1) {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if !saw_table && (line.starts_with("Table '") || line.starts_with("Table: '")) {
            saw_table = true;
            if let Some(tn) = extract_table_name(line) {
                table_name = tn.to_string();
            }
            if let Some(m) = parse_table_max(line) {
                table_max = m;
            }
            if let Some(b) = parse_button_seat(line) {
                button_seat = b;
            }
            body_start = idx + 1;
            continue;
        }
        if line.starts_with("Seat ") && line.contains(" in chips") {
            if let Some(seat) = parse_ps_seat_line(line) {
                let sidx = seats.len();
                let sno = seat.seat_no;
                let sname = seat.player_name.clone();
                if seat.bounty > 0 {
                    // Ensure PKO format if bounties are listed on seats
                }
                seat_map.insert(sname.clone(), sidx);
                raw_name_to_seat_no.push((sname, sno));
                active_in_hand.push(!seat.is_sitting_out);
                seats.push(seat);
            }
            body_start = idx + 1;
            continue;
        }
        // Stop seat scan once posts/hole cards begin
        if line.starts_with("***") || line.contains(": posts ") || line.starts_with("Dealt to ") {
            body_start = idx;
            break;
        }
    }

    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }
    if table_max == 0 {
        table_max = seats.len() as u8;
    }

    // Sort player prefixes longest-first for unambiguous uncoloned line matching
    raw_name_to_seat_no.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

    let mut events: Vec<RawEvent> = Vec::new();
    let mut boards = BoardSet::EMPTY;
    let mut street_prog = StreetProgression::default();
    let mut current_street = Street::Preflop;
    let mut showdown_board_idx: u8 = 0;
    let mut in_summary = false;
    let mut is_rit = false;
    let mut ante_units = header_ante;
    let mut straddle_units: Units = 0;
    let mut rake_units: Units = 0;
    let mut jackpot_units: Units = 0;
    let mut cashout_fee_units: Units = 0;
    let mut total_pot_reported: Option<Units> = None;
    let mut has_action_collect = false;
    let mut has_uncalled = false;
    let mut summary_collects: Vec<(u8, Units)> = Vec::new();
    let mut seat_had_any_activity = vec![false; seats.len()];
    let mut seat_dead_posted = vec![0 as Units; seats.len()];

    let lookup_seat = |name: &str, map: &HashMap<String, usize>| -> Option<usize> {
        let trimmed = name.trim();
        map.get(trimmed).copied().or_else(|| {
            if trimmed.is_empty() {
                None
            } else {
                map.get(name).copied()
            }
        })
    };

    for &raw_line in &lines[body_start..] {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with("*** SUMMARY ***") {
            in_summary = true;
            continue;
        }

        if in_summary {
            parse_ps_summary_line(
                line,
                &mut seats,
                &mut boards,
                &mut total_pot_reported,
                &mut rake_units,
                &mut jackpot_units,
                &mut summary_collects,
            );
            continue;
        }

        if line.starts_with("*** ") {
            if line.starts_with("*** HOLE CARDS ***") {
                street_prog.on_hole_cards()?;
                current_street = Street::Preflop;
            } else if line.starts_with("*** FIRST SHOW DOWN ***")
                || line.starts_with("*** FIRST SHOWDOWN ***")
            {
                street_prog.on_showdown(0)?;
                current_street = Street::Showdown;
                showdown_board_idx = 0;
                is_rit = true;
            } else if line.starts_with("*** SECOND SHOW DOWN ***")
                || line.starts_with("*** SECOND SHOWDOWN ***")
            {
                street_prog.on_showdown(1)?;
                current_street = Street::Showdown;
                showdown_board_idx = 1;
                is_rit = true;
            } else if line.starts_with("*** THIRD SHOW DOWN ***")
                || line.starts_with("*** THIRD SHOWDOWN ***")
            {
                street_prog.on_showdown(2)?;
                current_street = Street::Showdown;
                showdown_board_idx = 2;
                is_rit = true;
            } else if line.starts_with("*** SHOW DOWN ***") || line.starts_with("*** SHOWDOWN ***") {
                street_prog.on_showdown(0)?;
                current_street = Street::Showdown;
                showdown_board_idx = 0;
            } else if line.starts_with("*** FIRST FLOP ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::Flop, &cards, &mut boards)?;
                current_street = Street::Flop;
            } else if line.starts_with("*** SECOND FLOP ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(1, Street::Flop, &cards, &mut boards)?;
            } else if line.starts_with("*** THIRD FLOP ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(2, Street::Flop, &cards, &mut boards)?;
            } else if line.starts_with("*** FLOP ***") {
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::Flop, &cards, &mut boards)?;
                current_street = Street::Flop;
            } else if line.starts_with("*** FIRST TURN ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::Turn, &cards, &mut boards)?;
                current_street = Street::Turn;
            } else if line.starts_with("*** SECOND TURN ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(1, Street::Turn, &cards, &mut boards)?;
            } else if line.starts_with("*** TURN ***") {
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::Turn, &cards, &mut boards)?;
                current_street = Street::Turn;
            } else if line.starts_with("*** FIRST RIVER ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::River, &cards, &mut boards)?;
                current_street = Street::River;
            } else if line.starts_with("*** SECOND RIVER ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(1, Street::River, &cards, &mut boards)?;
            } else if line.starts_with("*** RIVER ***") {
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::River, &cards, &mut boards)?;
                current_street = Street::River;
            }
            continue;
        }

        // Dealt to <nick> [cards]
        if let Some(rest) = line.strip_prefix("Dealt to ") {
            if let Some(open) = rest.rfind('[') {
                let nick = rest[..open].trim();
                let cards = parse_cards_in_brackets(&rest[open..]);
                if !cards.is_empty() {
                    if let Some(sidx) = lookup_seat(nick, &seat_map) {
                        seats[sidx].hole_cards = HoleCards::from_slice(&cards);
                        seats[sidx].is_hero = true;
                        seat_had_any_activity[sidx] = true;
                    }
                }
            }
            continue;
        }

        // Uncalled bet (X) returned to <nick>
        if let Some(rest) = line.strip_prefix("Uncalled bet (") {
            if let Some(close) = rest.find(") returned to ") {
                if let Some(amt) = parse_units(&rest[..close]) {
                    let nick = rest[close + 14..].trim();
                    if let Some(sidx) = lookup_seat(nick, &seat_map) {
                        let sno = seats[sidx].seat_no;
                        seat_had_any_activity[sidx] = true;
                        has_uncalled = true;
                        events.push(RawEvent::simple(
                            sno,
                            current_street,
                            ActionKind::UncalledReturn,
                            amt,
                        ));
                    }
                }
            }
            continue;
        }

        // Action lines with colon `<nick>: <action>`
        if let Some((sidx, act_str)) = split_actor_colon(raw_line, &seat_map) {
            let sno = seats[sidx].seat_no;
            let act = act_str.trim();
            if let Some(ev_list) = parse_ps_colon_action(
                sno,
                current_street,
                act,
                sb_units,
                bb_units,
                seat_dead_posted[sidx],
                &mut ante_units,
                &mut straddle_units,
                &mut seats[sidx],
            ) {
                if !ev_list.is_empty() {
                    seat_had_any_activity[sidx] = true;
                    for e in &ev_list {
                        if e.action == ActionKind::PostDead {
                            seat_dead_posted[sidx] += e.amount;
                        }
                    }
                }
                events.extend(ev_list);
            }
            continue;
        }

        // Uncoloned `<nick> collected X from ...` or `<nick> cashed out ...`
        if let Some((sno, rest)) = match_player_prefix(line, &raw_name_to_seat_no) {
            let r = rest.trim();
            if let Some(after_col) = r.strip_prefix("collected ") {
                let amt_tok = after_col.split_whitespace().next().unwrap_or("");
                if let Some(amt) = parse_units(amt_tok) {
                    if let Some(sidx) = seats.iter().position(|s| s.seat_no == sno) {
                        seat_had_any_activity[sidx] = true;
                    }
                    let is_side_pot = crate::group_a::ps_common::contains_ascii_ci(after_col, b"side pot");
                    let board_idx = if crate::group_a::ps_common::contains_ascii_ci(after_col, b"board 3")
                        || (!is_side_pot && crate::group_a::ps_common::contains_ascii_ci(after_col, b"pot-3"))
                    {
                        2
                    } else if crate::group_a::ps_common::contains_ascii_ci(after_col, b"board 2")
                        || (!is_side_pot && crate::group_a::ps_common::contains_ascii_ci(after_col, b"pot-2"))
                    {
                        1
                    } else {
                        showdown_board_idx
                    };
                    has_action_collect = true;
                    let mut ev = RawEvent::simple(sno, Street::Showdown, ActionKind::Collect, amt);
                    ev.board_idx = board_idx;
                    events.push(ev);
                }
            } else if let Some(after_co) = r.strip_prefix("cashed out") {
                // `cashed out the hand for $X | Cash Out Fee $Y`
                if let Some(for_pos) = after_co.find(" for ") {
                    let after_for = after_co[for_pos + 5..].trim();
                    let amt_tok = after_for.split_whitespace().next().unwrap_or("");
                    if let Some(amt) = parse_units(amt_tok) {
                        if let Some(sidx) = seats.iter().position(|s| s.seat_no == sno) {
                            seat_had_any_activity[sidx] = true;
                        }
                        has_action_collect = true;
                        events.push(RawEvent::simple(
                            sno,
                            Street::Showdown,
                            ActionKind::CashOut,
                            amt,
                        ));
                    }
                }
                if let Some(fee_pos) = after_co.to_ascii_lowercase().find("fee ") {
                    let fee_tok = after_co[fee_pos + 4..]
                        .split_whitespace()
                        .next()
                        .unwrap_or("");
                    if let Some(fee) = parse_units(fee_tok) {
                        cashout_fee_units += fee;
                    }
                }
            }
        }
    }

    // Synthesize collects from summary if action zone had none, and mark winners active
    if !has_action_collect {
        for &(sno, amt) in &summary_collects {
            if amt > 0 {
                if let Some(sidx) = seats.iter().position(|s| s.seat_no == sno) {
                    seat_had_any_activity[sidx] = true;
                }
                events.push(RawEvent::simple(sno, Street::Showdown, ActionKind::Collect, amt));
            }
        }
    }

    // Keep ONLY seats that actually participated (posted, acted, dealt, showed/mucked, returned, or collected).
    let _ = active_in_hand;
    let mut keep_seats = Vec::with_capacity(seats.len());
    for (i, mut s) in seats.into_iter().enumerate() {
        if seat_had_any_activity[i] {
            s.is_sitting_out = false;
            keep_seats.push(s);
        }
    }
    let seats = keep_seats;
    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    // Chico-style normalization: 1v1 all-in call written as `raises ... + Uncalled bet returned`
    if opts.normalize_hu_allin_raise {
        normalize_hu_allin_call_written_as_raise(&seats, &mut events);
    }

    // Optional missing uncalled bet recovery
    if opts.infer_missing_uncalled && !has_uncalled {
        infer_uncalled_if_needed(&seats, &mut events, rake_units + jackpot_units + cashout_fee_units, bb_units);
    }

    // Upgrade format to PKO if seats carry bounties
    let final_format = if format == GameFormat::Mtt && seats.iter().any(|s| s.bounty > 0) {
        GameFormat::Pko
    } else {
        format
    };

    Ok(RawParsedHand {
        room,
        room_hand_id: hand_id,
        tournament_id,
        table_name,
        game_type,
        format: final_format,
        currency,
        table_max,
        button_seat,
        timestamp_utc,
        sb_units,
        bb_units,
        ante_units,
        straddle_units,
        buyin_cents,
        bounty_pool_cents,
        tournament_level,
        rake_units,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units,
        cashout_fee_units,
        total_pot_reported,
        is_rit,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats,
        events,
        boards,
        raw_text: raw_hand.to_string(),
    })
}

fn extract_after_hash(s: &str, marker: &str) -> Option<String> {
    let pos = s.find(marker)?;
    let rest = &s[pos + marker.len()..];
    let end = rest
        .find(|c: char| c == ':' || c == ',' || c.is_whitespace())
        .unwrap_or(rest.len());
    let id = &rest[..end];
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

fn parse_ps_seat_line(line: &str) -> Option<RawSeat> {
    let rest = line.strip_prefix("Seat ")?;
    let colon = rest.find(':')?;
    let seat_no = rest[..colon].trim().parse::<u8>().ok()?;
    let after_colon = &rest[colon + 1..];
    // Find `(` that precedes `in chips` (from the right to handle player names containing `(`)
    let in_chips_pos = after_colon.rfind(" in chips")?;
    let open_paren = after_colon[..in_chips_pos].rfind('(')?;
    let raw_name = after_colon[..open_paren].trim();
    let player_name = if raw_name.is_empty() {
        format!("__EMPTY_SEAT_{seat_no}")
    } else {
        raw_name.to_string()
    };
    let stack_str = after_colon[open_paren + 1..in_chips_pos].trim();
    let starting_stack = parse_units(stack_str)?;
    let tail = &after_colon[in_chips_pos + 9..];
    let mut bounty: Units = 0;
    if let Some(bpos) = tail.to_ascii_lowercase().find("bounty") {
        let before_b = tail[..bpos].trim().trim_start_matches(',');
        if let Some(tok) = before_b.split_whitespace().last() {
            if let Some(u) = parse_units(tok) {
                bounty = u;
            }
        }
    }
    let tail_lo = tail.to_ascii_lowercase();
    let is_sitting_out = tail_lo.contains("is sitting out") || tail_lo.contains("out of hand");
    Some(RawSeat {
        seat_no,
        player_name,
        starting_stack,
        bounty,
        hole_cards: HoleCards::EMPTY,
        is_hero: false,
        is_sitting_out,
        showed_hand: false,
        mucked_hand: false,
    })
}

fn split_actor_colon<'a>(
    raw_line: &'a str,
    seat_map: &HashMap<String, usize>,
) -> Option<(usize, &'a str)> {
    // Try every ": " position so nicks containing ':' still resolve accurately
    let mut search_from = 0usize;
    while let Some(rel) = raw_line[search_from..].find(": ") {
        let pos = search_from + rel;
        let cand = raw_line[..pos].trim();
        if let Some(&sidx) = seat_map.get(cand) {
            return Some((sidx, &raw_line[pos + 2..]));
        }
        search_from = pos + 2;
    }
    // Also handle `<nick>:` at end or without space
    if let Some(pos) = raw_line.find(':') {
        let cand = raw_line[..pos].trim();
        if let Some(&sidx) = seat_map.get(cand) {
            return Some((sidx, &raw_line[pos + 1..]));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn parse_ps_colon_action(
    sno: u8,
    street: Street,
    act: &str,
    sb_units: Units,
    bb_units: Units,
    seat_dead_posted: Units,
    ante_units: &mut Units,
    straddle_units: &mut Units,
    seat: &mut RawSeat,
) -> Option<Vec<RawEvent>> {
    let lower = act.to_ascii_lowercase();
    let is_allin = lower.contains("all-in")
        || lower.contains("allin")
        || lower.contains("reached the");
    let clean = if let Some(pos) = lower
        .find("and is all-in")
        .or_else(|| lower.find("(all-in)"))
        .or_else(|| lower.find("(allin)"))
    {
        act[..pos].trim()
    } else {
        act.trim()
    };

    if clean == "folds" || clean.starts_with("folds ") {
        if let Some(after) = clean.strip_prefix("folds ") {
            let hc = HoleCards::parse_bracketed(after);
            if !hc.is_empty() && seat.hole_cards.is_empty() {
                seat.hole_cards = hc;
            }
        }
        return Some(vec![RawEvent::simple(sno, street, ActionKind::Fold, 0)]);
    }
    if clean == "checks" || clean.starts_with("checks ") {
        return Some(vec![RawEvent::simple(sno, street, ActionKind::Check, 0)]);
    }
    if let Some(rest) = clean.strip_prefix("calls ") {
        let amt = parse_units(rest.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Call, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean.strip_prefix("bets ") {
        let amt = parse_units(rest.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Bet, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean.strip_prefix("raises ") {
        // `raises X to Y`
        if let Some(to_pos) = rest.find(" to ") {
            let add_amt = parse_units(rest[..to_pos].trim());
            let to_tok = rest[to_pos + 4..].split_whitespace().next()?;
            let mut to_amt = parse_units(to_tok)?;
            // Chico/HisHands includes the dead SB inside `to Y` after `posts small & big blinds`:
            // e.g. dead=$0.50 + live=$1.00, `raises $1.00 to $2.5` -> real live raise target is `$2.00`!
            if street == Street::Preflop && seat_dead_posted > 0 {
                if let Some(a) = add_amt {
                    if to_amt == a + bb_units + seat_dead_posted {
                        to_amt -= seat_dead_posted;
                    }
                }
            }
            return Some(vec![RawEvent {
                actor_seat: sno,
                street,
                action: ActionKind::Raise,
                amount: to_amt,
                is_raise_to: true,
                is_allin_marked: is_allin,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            }]);
        }
        // Fallback `raises X`
        let amt = parse_units(rest.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Raise, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean
        .strip_prefix("posts the ante ")
        .or_else(|| clean.strip_prefix("posts ante "))
    {
        let amt = parse_units(rest.split_whitespace().next()?)?;
        if amt > 0 && *ante_units == 0 {
            *ante_units = amt;
        }
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostAnte, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean
        .strip_prefix("posts small blind ")
        .or_else(|| clean.strip_prefix("posts the small blind "))
    {
        let amt = parse_units(rest.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostSb, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean
        .strip_prefix("posts big blind ")
        .or_else(|| clean.strip_prefix("posts the big blind "))
    {
        let amt = parse_units(rest.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostBb, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean
        .strip_prefix("posts small & big blinds ")
        .or_else(|| clean.strip_prefix("posts small & big blind "))
    {
        let amt = parse_units(rest.split_whitespace().next()?)?;
        let dead = (amt - bb_units).max(0).min(sb_units.max(amt - bb_units));
        let live = (amt - dead).max(0);
        let mut out = Vec::new();
        if dead > 0 {
            out.push(RawEvent::simple(sno, Street::Preflop, ActionKind::PostDead, dead));
        }
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostBb, live);
        ev.is_allin_marked = is_allin;
        out.push(ev);
        return Some(out);
    }
    if let Some(rest) = clean
        .strip_prefix("posts straddle ")
        .or_else(|| clean.strip_prefix("posts the straddle "))
        .or_else(|| clean.strip_prefix("posts live straddle "))
    {
        let amt = parse_units(rest.split_whitespace().next()?)?;
        if amt > *straddle_units {
            *straddle_units = amt;
        }
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostStraddle, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean
        .strip_prefix("posts dead blind ")
        .or_else(|| clean.strip_prefix("posts dead "))
    {
        let amt = parse_units(rest.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostDead, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean.strip_prefix("posts auto-allin ") {
        let amt = parse_units(rest.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostAutoAllin, amt);
        ev.is_allin_marked = true;
        return Some(vec![ev]);
    }
    if clean.starts_with("shows [") {
        let cards = parse_cards_in_brackets(clean);
        if !cards.is_empty() && seat.hole_cards.is_empty() {
            seat.hole_cards = HoleCards::from_slice(&cards);
        }
        seat.showed_hand = true;
        return Some(vec![RawEvent::simple(sno, Street::Showdown, ActionKind::Show, 0)]);
    }
    if clean.starts_with("mucks hand") || clean == "mucks" {
        seat.mucked_hand = true;
        return Some(vec![RawEvent::simple(sno, Street::Showdown, ActionKind::Muck, 0)]);
    }
    None
}

fn parse_ps_summary_line(
    line: &str,
    seats: &mut [RawSeat],
    boards: &mut BoardSet,
    total_pot_reported: &mut Option<Units>,
    rake_units: &mut Units,
    jackpot_units: &mut Units,
    summary_collects: &mut Vec<(u8, Units)>,
) {
    if line.starts_with("Total pot ") {
        for part in line.split('|') {
            let p = part.trim();
            if let Some(rest) = p.strip_prefix("Total pot ") {
                if let Some(tok) = rest.split_whitespace().next() {
                    if let Some(u) = parse_units(tok) {
                        *total_pot_reported = Some(u);
                    }
                }
            } else if let Some(rest) = p.strip_prefix("Rake ") {
                if let Some(tok) = rest.split_whitespace().next() {
                    if let Some(u) = parse_units(tok) {
                        *rake_units = u;
                    }
                }
            } else if let Some(rest) = p
                .strip_prefix("Jackpot ")
                .or_else(|| p.strip_prefix("JP "))
                .or_else(|| p.strip_prefix("Bingo "))
            {
                if let Some(tok) = rest.split_whitespace().next() {
                    if let Some(u) = parse_units(tok) {
                        *jackpot_units += u;
                    }
                }
            }
        }
        return;
    }

    if line.starts_with("Board [") || line.starts_with("FIRST Board [") {
        if boards.lens[0] == 0 {
            let cards = parse_cards_in_brackets(line);
            if !cards.is_empty() {
                boards.set_board(0, &cards);
            }
        }
        return;
    }
    if line.starts_with("SECOND Board [") {
        if boards.lens[1] == 0 {
            let cards = parse_cards_in_brackets(line);
            if !cards.is_empty() {
                boards.set_board(1, &cards);
            }
        }
        return;
    }

    if let Some(rest) = line.strip_prefix("Seat ") {
        if let Some(colon) = rest.find(':') {
            if let Ok(sno) = rest[..colon].trim().parse::<u8>() {
                let tail = &rest[colon + 1..];
                // Fill hole cards if shown/mucked in summary
                if tail.contains(" showed [") || tail.contains(" mucked [") {
                    let cards = parse_cards_in_brackets(tail);
                    if !cards.is_empty() {
                        if let Some(seat) = seats.iter_mut().find(|s| s.seat_no == sno) {
                            if seat.hole_cards.is_empty() {
                                seat.hole_cards = HoleCards::from_slice(&cards);
                            }
                            if tail.contains(" showed [") {
                                seat.showed_hand = true;
                            }
                        }
                    }
                }
                // Fallback collected/won amount in summary
                if let Some(amt) = extract_summary_won_amount(tail) {
                    summary_collects.push((sno, amt));
                }
            }
        }
    }
}

pub fn extract_summary_won_amount(tail: &str) -> Option<Units> {
    for pat in ["collected (", "won ("] {
        if let Some(pos) = tail.find(pat) {
            let after = &tail[pos + pat.len()..];
            if let Some(close) = after.find(')') {
                if let Some(u) = parse_units(&after[..close]) {
                    return Some(u);
                }
            }
        }
    }
    for pat in [" and won ", " won "] {
        if let Some(pos) = tail.find(pat) {
            let after = &tail[pos + pat.len()..];
            let tok = after.split_whitespace().next()?;
            if let Some(u) = parse_units(tok) {
                return Some(u);
            }
        }
    }
    None
}

/// Normalize heads-up call over an all-in written as `raises ...` + `Uncalled bet returned` (Chico).
///
/// Exact invariant: on any street, if actor `S` makes a `Raise` (target `Y > prev_max_bet`) when
/// the prior aggressor is already all-in AND every other non-folded seat is all-in (zero other
/// seats act on this street after `S`) AND there is a matching `UncalledReturn(Y - prev_max_bet)`
/// to `S` on the same street, convert `S`'s raise into `Call(prev_max_bet - s_street_bet_before)`
/// and drop the redundant `UncalledReturn`.
pub fn normalize_hu_allin_call_written_as_raise(seats: &[RawSeat], events: &mut Vec<RawEvent>) {
    let n = seats.len();
    let mut seat_to_idx = [0xFFu8; 32];
    for (i, s) in seats.iter().enumerate() {
        if (s.seat_no as usize) < seat_to_idx.len() {
            seat_to_idx[s.seat_no as usize] = i as u8;
        }
    }

    let mut stacks: Vec<Units> = seats.iter().map(|s| s.starting_stack.max(0)).collect();
    let mut street_bet: Vec<Units> = vec![0; n];
    let mut folded: Vec<bool> = vec![false; n];
    let mut allin: Vec<bool> = vec![false; n];
    let mut cur_street = Street::Preflop;
    let mut max_bet: Units = 0;

    let mut replacements: Vec<(usize, RawEvent, usize)> = Vec::new();

    for i in 0..events.len() {
        let ev = &events[i];
        if ev.street.is_betting_street() && ev.street != cur_street {
            cur_street = ev.street;
            street_bet.fill(0);
            max_bet = 0;
        }
        let idx = if (ev.actor_seat as usize) < seat_to_idx.len() {
            let v = seat_to_idx[ev.actor_seat as usize];
            if v == 0xFF {
                continue;
            }
            v as usize
        } else {
            continue;
        };

        match ev.action {
            ActionKind::PostAnte | ActionKind::PostDead => {
                let add = ev.amount.max(0).min(stacks[idx]);
                stacks[idx] -= add;
                if stacks[idx] == 0 && add > 0 {
                    allin[idx] = true;
                }
            }
            ActionKind::PostSb | ActionKind::PostBb | ActionKind::PostStraddle | ActionKind::PostAutoAllin => {
                let add = ev.amount.max(0).min(stacks[idx]);
                stacks[idx] -= add;
                street_bet[idx] += add;
                if street_bet[idx] > max_bet {
                    max_bet = street_bet[idx];
                }
                if stacks[idx] == 0 && add > 0 {
                    allin[idx] = true;
                }
            }
            ActionKind::Fold => {
                folded[idx] = true;
            }
            ActionKind::Call => {
                let to_call = (max_bet - street_bet[idx]).max(0);
                let req = if ev.amount > 0 { ev.amount } else { to_call };
                let add = req.min(stacks[idx]);
                stacks[idx] -= add;
                street_bet[idx] += add;
                if stacks[idx] == 0 {
                    allin[idx] = true;
                }
            }
            ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => {
                let desired_add = if ev.action == ActionKind::AllIn && ev.amount <= 0 {
                    stacks[idx]
                } else if ev.is_raise_to {
                    (ev.amount - street_bet[idx]).max(0)
                } else {
                    ev.amount.max(0)
                };
                let add = desired_add.min(stacks[idx]);
                let new_bet = street_bet[idx] + add;

                if ev.action == ActionKind::Raise && max_bet > 0 && new_bet > max_bet {
                    // Check if every other non-folded seat is ALREADY all-in
                    let other_live_with_chips = (0..n)
                        .any(|j| j != idx && !folded[j] && !allin[j] && stacks[j] > 0);
                    let any_other_allin = (0..n).any(|j| j != idx && !folded[j] && allin[j]);
                    if !other_live_with_chips && any_other_allin {
                        let excess = new_bet - max_bet;
                        // Verify no other decision follows on this street AND matching UncalledReturn exists
                        let mut matching_uncalled = None;
                        let mut other_acted = false;
                        for (k, next_ev) in events.iter().enumerate().skip(i + 1) {
                            if next_ev.street != cur_street {
                                break;
                            }
                            if next_ev.action.is_decision() && next_ev.actor_seat != ev.actor_seat {
                                other_acted = true;
                                break;
                            }
                            if next_ev.action == ActionKind::UncalledReturn
                                && next_ev.actor_seat == ev.actor_seat
                                && (next_ev.amount - excess).abs() <= 100
                            {
                                matching_uncalled = Some(k);
                                break;
                            }
                        }
                        if !other_acted {
                            if let Some(unc_idx) = matching_uncalled {
                                let call_amt = (max_bet - street_bet[idx]).max(0).min(stacks[idx]);
                                let call_ev = RawEvent {
                                    actor_seat: ev.actor_seat,
                                    street: ev.street,
                                    action: ActionKind::Call,
                                    amount: call_amt,
                                    is_raise_to: false,
                                    is_allin_marked: call_amt >= stacks[idx],
                                    board_idx: 0,
                                    time_ms: ev.time_ms,
                                    synthesized: false,
                                };
                                stacks[idx] -= call_amt;
                                street_bet[idx] += call_amt;
                                if stacks[idx] == 0 {
                                    allin[idx] = true;
                                }
                                replacements.push((i, call_ev, unc_idx));
                                continue;
                            }
                        }
                    }
                }

                stacks[idx] -= add;
                street_bet[idx] = new_bet;
                if new_bet > max_bet {
                    max_bet = new_bet;
                }
                if stacks[idx] == 0 || ev.is_allin_marked {
                    allin[idx] = true;
                }
            }
            ActionKind::UncalledReturn => {
                let ret = ev.amount.max(0);
                stacks[idx] += ret;
            }
            _ => {}
        }
    }

    if !replacements.is_empty() {
        let mut to_remove = vec![false; events.len()];
        for (ev_idx, new_ev, unc_idx) in replacements {
            events[ev_idx] = new_ev;
            to_remove[unc_idx] = true;
        }
        let mut idx = 0usize;
        events.retain(|_| {
            let keep = !to_remove[idx];
            idx += 1;
            keep
        });
    }
}

/// If a hand omitted its `Uncalled bet` line and has a clean top1 - top2 excess matching the
/// accounting imbalance, insert the `UncalledReturn` event right before Showdown/Collect.
pub fn infer_uncalled_if_needed(
    seats: &[RawSeat],
    events: &mut Vec<RawEvent>,
    total_fees: Units,
    bb_units: Units,
) {
    let n = seats.len();
    let mut seat_to_idx = [0xFFu8; 32];
    for (i, s) in seats.iter().enumerate() {
        if (s.seat_no as usize) < seat_to_idx.len() {
            seat_to_idx[s.seat_no as usize] = i as u8;
        }
    }
    let mut stacks: Vec<Units> = seats.iter().map(|s| s.starting_stack.max(0)).collect();
    let mut put: Vec<Units> = vec![0; n];
    let mut street_bet: Vec<Units> = vec![0; n];
    let mut folded: Vec<bool> = vec![false; n];
    let mut total_col: Units = 0;
    let mut cur_street = Street::Preflop;
    let mut last_bet_street = Street::Preflop;
    let mut max_bet: Units = 0;
    let mut insert_pos = events.len();

    for (ev_i, ev) in events.iter().enumerate() {
        if ev.street.is_betting_street() && ev.street != cur_street {
            cur_street = ev.street;
            street_bet.fill(0);
            max_bet = 0;
        }
        if matches!(ev.action, ActionKind::Collect | ActionKind::CashOut | ActionKind::Show | ActionKind::Muck)
            && insert_pos == events.len()
        {
            insert_pos = ev_i;
        }
        let idx = if (ev.actor_seat as usize) < seat_to_idx.len() {
            let v = seat_to_idx[ev.actor_seat as usize];
            if v == 0xFF {
                continue;
            }
            v as usize
        } else {
            continue;
        };
        match ev.action {
            ActionKind::PostAnte | ActionKind::PostDead => {
                let add = ev.amount.max(0).min(stacks[idx]);
                stacks[idx] -= add;
                put[idx] += add;
            }
            ActionKind::PostSb | ActionKind::PostBb | ActionKind::PostStraddle | ActionKind::PostAutoAllin => {
                let add = ev.amount.max(0).min(stacks[idx]);
                stacks[idx] -= add;
                put[idx] += add;
                street_bet[idx] += add;
                if street_bet[idx] > max_bet {
                    max_bet = street_bet[idx];
                }
                last_bet_street = cur_street;
            }
            ActionKind::Fold => folded[idx] = true,
            ActionKind::Call => {
                let to_call = (max_bet - street_bet[idx]).max(0);
                let req = if ev.amount > 0 { ev.amount } else { to_call };
                let add = req.min(stacks[idx]);
                stacks[idx] -= add;
                put[idx] += add;
                street_bet[idx] += add;
            }
            ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => {
                let desired_add = if ev.action == ActionKind::AllIn && ev.amount <= 0 {
                    stacks[idx]
                } else if ev.is_raise_to {
                    (ev.amount - street_bet[idx]).max(0)
                } else {
                    ev.amount.max(0)
                };
                let add = desired_add.min(stacks[idx]);
                stacks[idx] -= add;
                put[idx] += add;
                street_bet[idx] += add;
                if street_bet[idx] > max_bet {
                    max_bet = street_bet[idx];
                    last_bet_street = cur_street;
                }
            }
            ActionKind::Collect | ActionKind::CashOut => {
                total_col += ev.amount.max(0);
            }
            _ => {}
        }
    }

    let total_put: Units = put.iter().sum();
    let imbalance = total_put - total_col - total_fees;
    let tol = 100.max(bb_units / 100);
    if imbalance <= tol {
        return;
    }

    // Find top1 and top2 contributors
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| put[b].cmp(&put[a]));
    if order.len() < 2 {
        return;
    }
    let top1 = order[0];
    let top2 = order[1];
    let back = put[top1] - put[top2];
    if back > 0 && !folded[top1] && (back - imbalance).abs() <= tol {
        events.insert(
            insert_pos,
            RawEvent::simple(seats[top1].seat_no, last_bet_street, ActionKind::UncalledReturn, back),
        );
    }
}

/// Convert `f64` seconds or milliseconds cleanly; also clamp negative sentinel stacks.
#[inline]
pub fn default_sentinel_stack(bb_units: Units, min_needed: Units) -> Units {
    min_needed.max(bb_units.saturating_mul(100)).max(100 * UNIT_SCALE)
}
