use crate::group_a::ps_common::{
    build_exact_layers_and_collected, classify_collect_pot_bucket, is_cashout_declined_or_offer,
    is_summary_monetary_line, parse_cashout_tail_strict, parse_collect_board_idx,
    parse_leading_units, parse_required_collect_amount_and_validate_tail,
    parse_required_leading_units, parse_summary_pot_line_strict, record_collect_bucket,
    split_quoted_table, strip_action_keyword_ws, us_eastern_offset_secs,
    validate_reported_pot_and_buckets_with_showdown, CollectPotBucket, StreetProgression,
    SummaryPotLine,
};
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
    raw_hand.lines().take(5).find_map(|line| {
        split_quoted_table(line.trim_start()).map(|(name, _)| name)
    })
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
/// Checks explicit ISO codes and unlisted currency markers BEFORE bare symbols (such as `¥` or `$`)
/// so strings like `(¥50/¥100 JPY)` resolve to `Currency::Other` instead of `Currency::Cny`.
pub fn detect_currency(s: &str, is_tournament: bool) -> Currency {
    if is_tournament {
        return Currency::Chips;
    }
    if s.contains("USDT") || s.contains("CPCC") {
        Currency::Usdt
    } else if s.contains("EUR") {
        Currency::Eur
    } else if s.contains("GBP") {
        Currency::Gbp
    } else if s.contains("CNY") || s.contains("RMB") {
        Currency::Cny
    } else if s.contains("CAD") {
        Currency::Cad
    } else if s.contains("BRL") {
        Currency::Brl
    } else if s.contains("RUB") {
        Currency::Rub
    } else if s.contains("USD") {
        Currency::Usd
    } else if has_unlisted_currency_marker(s) {
        // Explicit marker we have no variant for: do not claim CNY/USD.
        Currency::Other
    } else if s.contains('₮') {
        Currency::Usdt
    } else if s.contains('€') {
        Currency::Eur
    } else if s.contains('£') {
        Currency::Gbp
    } else if s.contains('¥') {
        Currency::Cny
    } else if s.contains("C$") {
        Currency::Cad
    } else if s.contains("R$") {
        Currency::Brl
    } else if s.contains('₽') {
        Currency::Rub
    } else if s.contains('$') {
        Currency::Usd
    } else {
        Currency::Usd
    }
}

/// `true` when `s` has an upper-case unlisted ISO code in currency context
/// (standalone currency string, or adjacent to a numeric/stakes token outside `'...'` table names).
fn has_unlisted_currency_marker(s: &str) -> bool {
    let is_unlisted_iso = pd_model::is_unlisted_iso_currency_upper;
    let is_unlisted_dollar_prefix = |tok: &str| -> bool {
        if let Some((pfx, _)) = pd_model::strip_leading_currency(tok) {
            if pfx.ends_with('$')
                && pfx.len() >= 2
                && !matches!(pfx.to_ascii_uppercase().as_str(), "US$" | "CA$" | "C$" | "R$")
            {
                return true;
            }
            if matches!(
                pfx,
                "zł" | "Kč" | "kr." | "kr" | "Ft" | "lei" | "лв." | "лв" | "Br" | "Fr." | "S/"
                    | "Rs." | "Rs" | "Rp" | "RM" | "Bs." | "Bs" | "mBTC"
            ) {
                return true;
            }
        }
        if let Some((_, sfx)) = pd_model::strip_trailing_currency(tok) {
            if matches!(sfx, "zł" | "Kč" | "kr." | "kr" | "Ft" | "lei" | "лв." | "лв" | "Fr.") {
                return true;
            }
        }
        false
    };
    let trimmed = s.trim();
    if is_unlisted_iso(trimmed) {
        return true;
    }
    let is_numeric_amount_token = |raw_tok: &str| -> bool {
        let stripped = raw_tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ':' | '-'));
        !stripped.is_empty()
            && stripped.chars().any(|c| c.is_ascii_digit())
            && stripped.chars().all(|c| {
                c.is_ascii_digit()
                    || matches!(c, '.' | ',' | '/' | '+' | '(' | ')')
                    || pd_model::is_currency_symbol(c)
            })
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

    // Any unlisted Unicode currency symbol (`₴`, `₸`, `₺`, `₹`, `₩`, `₪`, `₫`, `฿`, `₱`, `₾`, ...)
    // outside single-quoted table names maps immediately to `Currency::Other`.
    if unquoted
        .chars()
        .any(|c| pd_model::is_currency_symbol(c) && !pd_model::is_listed_currency_symbol(c))
    {
        return true;
    }

    let is_unlisted_standalone_marker = |tok: &str| -> bool {
        matches!(
            tok,
            "zł" | "Kč" | "kr." | "kr" | "Ft" | "lei" | "лв." | "лв" | "Fr." | "Br" | "S/"
                | "Rs." | "Rs" | "Rp" | "RM" | "Bs." | "Bs" | "mBTC"
        )
    };
    let is_amt_word = |w: &str| -> bool {
        is_numeric_amount_token(w)
            || w.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ':'))
                .split('/')
                .any(|seg| {
                    let st = seg.trim();
                    !st.is_empty() && parse_units(st).is_some()
                })
    };

    let words: Vec<&str> = unquoted.split_whitespace().collect();
    for (idx, &w) in words.iter().enumerate() {
        let tok_trim = w.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ':'));
        let has_slash_marker = tok_trim.split('/').any(|seg| {
            let st = seg.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']'));
            is_unlisted_dollar_prefix(st) || is_unlisted_standalone_marker(st)
        });
        let prev_is_amt = (idx > 0 && is_amt_word(words[idx - 1]))
            || (idx >= 2
                && is_unlisted_standalone_marker(
                    words[idx - 1]
                        .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ':')),
                )
                && is_amt_word(words[idx - 2]));
        let next_is_amt = idx + 1 < words.len() && is_amt_word(words[idx + 1]);
        if has_slash_marker
            && (tok_trim.split('/').any(|seg| {
                is_unlisted_dollar_prefix(
                    seg.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']')),
                )
            }) || prev_is_amt
                || next_is_amt
                || is_amt_word(tok_trim))
        {
            return true;
        }
        let clean = w.trim_matches(|c: char| !c.is_ascii_alphabetic());
        if clean.is_empty() || !is_unlisted_iso(clean) {
            continue;
        }
        // Attached digits directly inside the same whitespace token (e.g. `100SEK`, `RUB50/100`)
        if tok_trim.len() > clean.len() && tok_trim.chars().any(|c| c.is_ascii_digit()) {
            return true;
        }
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
    let metadata = split_quoted_table(line).map_or(line, |(_, tail)| tail);
    let (before, _) = metadata.split_once("-max")?;
    before.rsplit(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// Parse `Seat #N is the button` (or `Seat #N is the dealer`).
pub fn parse_button_seat(line: &str) -> Option<u8> {
    let metadata = split_quoted_table(line).map_or(line, |(_, tail)| tail);
    let (_, rest) = metadata.split_once("Seat #")?;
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

/// Parse buy-in and bounty pool in currency cents from a fragment.
/// Delegates to canonical [`crate::tournament_meta::parse_tournament_buyin`].
pub fn parse_buyin_cents(s: &str) -> (i32, i32) {
    let pb = crate::tournament_meta::parse_tournament_buyin(s);
    (pb.buyin_cents, pb.bounty_pool_cents)
}

/// Returns `true` when `s` carries an explicit currency symbol or ISO currency code.
pub fn slice_has_currency_marker(s: &str) -> bool {
    if s.chars().any(pd_model::is_currency_symbol) {
        return true;
    }
    s.split(|c: char| !c.is_ascii_alphabetic())
        .any(pd_model::is_known_iso_currency_code)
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
            .split(|c: char| c.is_whitespace() || c == ')')
            .find(|t| !t.is_empty())
            .unwrap_or("");
        if let Some(a) = parse_units(tok.trim_end_matches(',')) {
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

    // Split at the slashes first: exports use both "$1/$2" and "$1 / $2".
    // Preserve the ante/sb/bb ordering for three amounts.
    let take_sb_tok = |s: &str| -> Option<Units> {
        let mut rev = s.split_whitespace().rev();
        let last = rev.next()?;
        if pd_model::is_standalone_currency_prefix(last)
            || pd_model::is_known_iso_currency_code(last)
            || matches!(last, "zł" | "Kč" | "kr." | "kr" | "Ft" | "lei" | "лв." | "лв" | "Fr.")
        {
            if let Some(prev) = rev.next() {
                if let Some(u) = parse_units(prev) {
                    return Some(u);
                }
            }
        }
        parse_units(last)
    };
    let mut parts = main_part.split('/');
    let first = take_sb_tok(parts.next()?)?;
    let second = parts.next()?;
    let (sb, last) = if let Some(third) = parts.next() {
        if parts.next().is_some() {
            return None;
        }
        ante = first;
        (parse_units(second.trim())?, third)
    } else {
        (first, second)
    };
    let bb = parse_leading_units(last)?;
    (bb > 0).then_some((sb, bb, ante))
}

/// Match a player name at the beginning of a line (longest name first) followed by a delimiter.
pub fn match_player_prefix<'a>(
    line: &'a str,
    names_by_len_desc: &[(String, u8)],
) -> Option<(u8, &'a str)> {
    match_player_prefix_if(line, names_by_len_desc, |_| true)
}

pub(crate) fn match_player_prefix_if<'a>(
    line: &'a str,
    names_by_len_desc: &[(String, u8)],
    valid_suffix: impl Fn(&str) -> bool,
) -> Option<(u8, &'a str)> {
    for (name, seat_no) in names_by_len_desc {
        if let Some(rest) = line.strip_prefix(name.as_str()) {
            // Ensure boundary: next char is space, ':', or end of line
            if (rest.is_empty() || rest.starts_with(':') || rest.starts_with(char::is_whitespace))
                && valid_suffix(rest)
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
    let unit_q: i128 = if (ded % 10_000) == 0
        && entries.iter().all(|(_, a)| *a >= 0 && (*a as i128) % 10_000 == 0)
    {
        10_000
    } else if (ded % 100) == 0
        && entries.iter().all(|(_, a)| *a >= 0 && (*a as i128) % 100 == 0)
    {
        100
    } else {
        1
    };
    let ded_q = ded / unit_q;
    let gross_q = gross_sum / unit_q;
    let mut shares: Vec<(usize, i128, i128)> = Vec::with_capacity(entries.len());
    let mut assigned: i128 = 0;
    for (i, &(_, amt)) in entries.iter().enumerate() {
        let a_q = amt.max(0) as i128 / unit_q;
        let num = ded_q * a_q;
        let q = num / gross_q;
        let r = num % gross_q;
        assigned += q;
        shares.push((i, q, r));
    }
    let mut rem = ded_q - assigned;
    // Distribute remaining quanta to largest remainders (tie-break by largest amount)
    shares.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| entries[b.0].1.cmp(&entries[a.0].1))
    });
    for s in &mut shares {
        if rem <= 0 {
            break;
        }
        let max_q = entries[s.0].1.max(0) as i128 / unit_q;
        if s.1 < max_q {
            s.1 += 1;
            rem -= 1;
        }
    }
    for (i, d, _) in shares {
        entries[i].1 = (entries[i].1 - (d * unit_q) as Units).max(0);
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

    let tournament = header
        .split_once("Tournament #")
        .map(|(_, tail)| crate::tournament_meta::split_tournament_header(tail))
        .filter(|(id, _)| !id.is_empty());
    let tournament_id = tournament.map(|(id, _)| id.to_owned());
    let is_tournament = tournament_id.is_some();
    let header_lo = header.to_ascii_lowercase();
    let is_fast_fold =
        !is_tournament && (header_lo.contains("zoom") || header_lo.contains("snap") || header_lo.contains("fast"));

    if let Some(variant) = crate::group_a::ps_common::detect_unsupported_ps_variant(header) {
        return Err(QuarantineReason::ParseError(format!(
            "{}: unsupported game variant ({variant}) in `{header}`",
            room.as_str()
        )));
    }

    let game_type = detect_game_type(header);
    let currency = detect_currency(header, is_tournament);

    let (sb_units, bb_units, header_ante) = parse_blinds_paren(header)
        .ok_or(QuarantineReason::InvalidBigBlind)?;

    let tournament_level = if let Some(lpos) = header.rfind("Level") {
        let after = header[lpos + 5..].trim_start();
        let tok = after
            .split(|c: char| c.is_whitespace() || c == '(')
            .next()
            .unwrap_or("");
        parse_level(tok)
    } else {
        0
    };

    let mut buyin_cents: i32 = 0;
    let mut bounty_pool_cents: i32 = 0;
    let mut buyin_currency = Currency::Chips;
    let mut buyin_known = false;
    let mut format_title = header;
    if let Some((_, slice)) = tournament {
        format_title = slice;
        let pb = crate::tournament_meta::parse_tournament_buyin(slice);
        buyin_cents = pb.buyin_cents;
        bounty_pool_cents = pb.bounty_pool_cents;
        buyin_currency = pb.currency;
        buyin_known = pb.known;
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
        if !saw_table && let Some((name, metadata)) = split_quoted_table(line) {
            saw_table = true;
            table_name = name.to_string();
            if let Some(m) = parse_table_max(metadata) {
                table_max = m;
            }
            if let Some(b) = parse_button_seat(metadata) {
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
        if line.starts_with("***")
            || line.starts_with("Dealt to ")
            || line.contains(": posts ")
            || (line.contains("posts ") && line.rsplit_once(':').is_some_and(|(actor, action)| {
                seat_map.contains_key(actor.trim()) && action.trim_start().starts_with("posts ")
            }))
        {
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
    let mut splash_fee_units: Units = 0;
    let mut jackpot_units: Units = 0;
    let mut cashout_fee_i: i128 = 0;
    let mut total_pot_reported: Option<Units> = None;
    let mut summary_pot = SummaryPotLine::default();
    let mut summary_monetary_buf = String::new();
    let mut has_action_collect = false;
    let mut has_uncalled = false;
    let mut summary_collects: Vec<(u8, Units)> = Vec::new();
    let mut raw_collects: Vec<(u8, CollectPotBucket, u8, Units)> = Vec::new();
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
                &mut summary_monetary_buf,
                &mut summary_collects,
            )?;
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

        // Match the longest name that leaves a valid PS delimiter. If "Nova"
        // and "Nova:" are seated, "Nova: raises" belongs to the former and
        // "Nova:: raises" to the latter. Payouts may omit the separator.
        if let Some((sno, rest)) = match_player_prefix_if(line, &raw_name_to_seat_no, |tail| {
            let tail = tail.trim_start();
            tail.starts_with(':')
                || strip_action_keyword_ws(tail, "collected").is_some()
                || tail.starts_with("cashed out")
        }) {
            let rest = rest.trim_start();
            let colon_action = rest.strip_prefix(':').map(str::trim_start);
            let r = colon_action.unwrap_or(rest);
            let Some(sidx) = seats.iter().position(|s| s.seat_no == sno) else { continue };
            if colon_action.is_some() && let Some(ev_list) = parse_ps_colon_action(
                sno,
                current_street,
                has_action_collect,
                r,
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
                continue;
            }

            // Both "nick collected ..." and "nick: collected ..." occur.
            if let Some(after_col) = strip_action_keyword_ws(r, "collected") {
                let (amt, _) =
                    parse_required_collect_amount_and_validate_tail(after_col, "collected")?;
                seat_had_any_activity[sidx] = true;
                let is_side_pot = crate::group_a::ps_common::contains_ascii_ci(after_col, b"side pot");
                let board_idx = parse_collect_board_idx(
                    after_col,
                    showdown_board_idx,
                    is_rit,
                    is_side_pot,
                    true,
                )?;
                has_action_collect = true;
                if amt > 0 {
                    let bucket = classify_collect_pot_bucket(after_col)?;
                    raw_collects.push((board_idx, bucket, sno, amt));
                }
                let mut ev = RawEvent::simple(sno, Street::Showdown, ActionKind::Collect, amt);
                ev.board_idx = board_idx;
                events.push(ev);
            } else if let Some(after_co) = r.strip_prefix("cashed out") {
                // `cashed out the hand for $X | Cash Out Fee $Y` (or colon/short variants)
                if !is_cashout_declined_or_offer(after_co) {
                    let trim_co = after_co.trim_start();
                    let rec = if let Some(after_for) = trim_co
                        .strip_prefix("the hand for ")
                        .or_else(|| trim_co.strip_prefix("for "))
                    {
                        parse_cashout_tail_strict(after_for, None, "cashed out")?
                    } else if let Some(pos) = trim_co.find(" for ") {
                        parse_cashout_tail_strict(&trim_co[pos + 5..], None, "cashed out")?
                    } else {
                        parse_cashout_tail_strict(trim_co.trim_start_matches(':').trim_start(), None, "cashed out")?
                    };
                    seat_had_any_activity[sidx] = true;
                    has_action_collect = true;
                    cashout_fee_i = cashout_fee_i
                        .checked_add(rec.fee as i128)
                        .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
                    events.push(RawEvent::simple(
                        sno,
                        Street::Showdown,
                        ActionKind::CashOut,
                        rec.payout,
                    ));
                }
            }
        }
    }

    if !summary_monetary_buf.is_empty() {
        let strict = parse_summary_pot_line_strict(&summary_monetary_buf);
        total_pot_reported = strict.total_pot.as_ref().and_then(|r| r.as_ref().ok().copied());
        rake_units = strict.rake;
        splash_fee_units = strict.splash_fee;
        jackpot_units = strict.jackpot;
        summary_pot = strict;
    }
    if let Some(err_msg) = summary_pot.first_error() {
        return Err(QuarantineReason::ParseError(err_msg));
    }
    if cashout_fee_i < 0 || cashout_fee_i > i64::MAX as i128 {
        return Err(QuarantineReason::ParseError("monetary sum overflow".to_string()));
    }
    let cashout_fee_units: Units = cashout_fee_i as Units;
    let total_fees_i: i128 = (rake_units as i128)
        + (splash_fee_units as i128)
        + (jackpot_units as i128)
        + (cashout_fee_units as i128);
    if total_fees_i < 0 || total_fees_i > i64::MAX as i128 {
        return Err(QuarantineReason::ParseError("aggregate fee overflow".to_string()));
    }
    let total_fees: Units = total_fees_i as Units;

    // Synthesize collects from summary if action zone had none, and mark winners active
    if !has_action_collect {
        for &(sno, amt) in &summary_collects {
            if amt > 0 {
                if let Some(sidx) = seats.iter().position(|s| s.seat_no == sno) {
                    seat_had_any_activity[sidx] = true;
                }
                raw_collects.push((0, CollectPotBucket::Untagged, sno, amt));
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
        infer_uncalled_if_needed(&seats, &mut events, total_fees, bb_units);
    }

    let has_seat_bounty = seats.iter().any(|s| s.bounty > 0);
    let mut final_format = if is_tournament {
        crate::tournament_meta::detect_tournament_format_canonical(
            room,
            format_title,
            "",
            has_seat_bounty,
            bounty_pool_cents,
        )
    } else if is_fast_fold {
        GameFormat::SnapZoom
    } else {
        GameFormat::Cash
    };
    if is_tournament
        && final_format == GameFormat::Mtt
        && !has_seat_bounty
        && bounty_pool_cents == 0
    {
        let total_start_chips: i128 = seats.iter().map(|s| s.starting_stack.max(0) as i128).sum();
        if crate::tournament_meta::is_pokerstars_spin_and_go(
            room,
            format_title,
            &table_name,
            table_max,
            tournament_id.as_deref(),
            total_start_chips,
        ) {
            final_format = GameFormat::BlastSpin;
        }
    }
    if is_tournament
        && !has_seat_bounty
        && final_format == GameFormat::Mtt
        && pd_model::raw_text_has_bounty_elim_award(raw_hand)
    {
        final_format = GameFormat::MysteryBounty;
    }

    let mut collect_buckets: Vec<((u8, CollectPotBucket), Units, u32)> = Vec::new();
    let mut seat_collects: Vec<(u8, CollectPotBucket, usize, Units)> = Vec::new();
    for &(bidx, bucket, sno, amt) in &raw_collects {
        if amt > 0 {
            if let Some(sidx) = seats.iter().position(|s| s.seat_no == sno) {
                record_collect_bucket(&mut collect_buckets, bidx, bucket, amt, sidx)?;
                seat_collects.push((bidx, bucket, sidx, amt));
            }
        }
    }

    let (put_per_seat, total_put_in, total_returned) = compute_put_and_returned(&seats, &events)?;
    let base_net_pot = total_put_in - total_returned;
    let (exact_layers, collected_by_seat) =
        build_exact_layers_and_collected(&seats, &events, &put_per_seat)?;
    let nlh_ctx = pd_model::pot_layers::compute_nlh_showdown_context(
        game_type,
        &seats,
        &boards,
        is_rit || boards.lens[1] > 0,
    );
    let has_cashout =
        cashout_fee_units != 0 || events.iter().any(|e| e.action == ActionKind::CashOut);
    if has_cashout {
        let explicit_payout_i: i128 = events
            .iter()
            .filter(|e| e.action == ActionKind::CashOut)
            .map(|e| e.amount.max(0) as i128)
            .sum();
        let pot_after_fees_i = (base_net_pot as i128)
            - (rake_units as i128)
            - (splash_fee_units as i128)
            - (jackpot_units as i128);
        let bound_hi_i = pot_after_fees_i.max(0) + 150;
        if explicit_payout_i + (cashout_fee_units as i128) > bound_hi_i {
            return Err(QuarantineReason::ChipImbalance {
                imbalance_units: (explicit_payout_i + (cashout_fee_units as i128) - bound_hi_i)
                    .clamp(1, i64::MAX as i128) as Units,
                bb_units,
            });
        }
    }
    if !has_cashout {
        validate_reported_pot_and_buckets_with_showdown(
            &summary_pot,
            &exact_layers,
            &collected_by_seat,
            base_net_pot,
            rake_units,
            splash_fee_units,
            jackpot_units,
            0,
            is_rit,
            boards.lens[1] > 0,
            final_format.chip_tolerance(bb_units),
            currency == Currency::Chips,
            bb_units,
            &collect_buckets,
            &seat_collects,
            nlh_ctx.as_ref().map(|c| c.ranks.as_slice()),
            nlh_ctx.as_ref(),
            false,
        )?;
    }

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
        buyin_currency,
        buyin_known,
        tournament_level,
        rake_units,
        splash_fee_units,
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
        let mut rev = before_b.split_whitespace().rev();
        if let Some(tok) = rev.next() {
            if let Some(u) = parse_units(tok) {
                bounty = u;
            } else if let Some(prev) = rev.next() {
                if let Some(u) = parse_units(&format!("{prev} {tok}")) {
                    bounty = u;
                } else if pd_model::is_standalone_currency_prefix(tok)
                    || pd_model::is_known_iso_currency_code(tok)
                {
                    if let Some(u) = parse_units(prev) {
                        bounty = u;
                    }
                }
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

#[allow(clippy::too_many_arguments)]
fn parse_ps_colon_action(
    sno: u8,
    street: Street,
    has_action_collect: bool,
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
        let amt = parse_leading_units(rest)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Call, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean.strip_prefix("bets ") {
        let amt = parse_leading_units(rest)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Bet, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean.strip_prefix("raises ") {
        // `raises X to Y`
        if let Some((increment, target)) = rest.split_once(" to ")
            .or_else(|| rest.strip_prefix("to ").map(|s| ("", s)))
        {
            let add_amt = parse_units(increment.trim());
            let mut to_amt = parse_leading_units(target)?;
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
        let amt = parse_leading_units(rest)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Raise, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean
        .strip_prefix("posts the ante ")
        .or_else(|| clean.strip_prefix("posts ante "))
    {
        let amt = parse_leading_units(rest)?;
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
        let amt = parse_leading_units(rest)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostSb, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean
        .strip_prefix("posts big blind ")
        .or_else(|| clean.strip_prefix("posts the big blind "))
        .or_else(|| clean.strip_prefix("posts button blind "))
        .or_else(|| clean.strip_prefix("posts the button blind "))
    {
        let amt = parse_leading_units(rest)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostBb, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean
        .strip_prefix("posts small & big blinds ")
        .or_else(|| clean.strip_prefix("posts small & big blind "))
    {
        let amt = parse_leading_units(rest)?;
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
        let amt = parse_leading_units(rest)?;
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
        let amt = parse_leading_units(rest)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostDead, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(rest) = clean.strip_prefix("posts auto-allin ") {
        let amt = parse_leading_units(rest)?;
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
        let show_street = if has_action_collect {
            Street::Showdown
        } else {
            street
        };
        return Some(vec![RawEvent::simple(sno, show_street, ActionKind::Show, 0)]);
    }
    if clean.starts_with("mucks hand") || clean == "mucks" {
        seat.mucked_hand = true;
        let show_street = if has_action_collect {
            Street::Showdown
        } else {
            street
        };
        return Some(vec![RawEvent::simple(sno, show_street, ActionKind::Muck, 0)]);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn parse_ps_summary_line(
    line: &str,
    seats: &mut [RawSeat],
    boards: &mut BoardSet,
    summary_monetary_buf: &mut String,
    summary_collects: &mut Vec<(u8, Units)>,
) -> Result<(), QuarantineReason> {
    if is_summary_monetary_line(line) {
        if !summary_monetary_buf.is_empty() {
            summary_monetary_buf.push('\n');
        }
        summary_monetary_buf.push_str(line);
        return Ok(());
    }

    if line.starts_with("Board [") || line.starts_with("FIRST Board [") {
        if boards.lens[0] == 0 {
            let cards = parse_cards_in_brackets(line);
            if !cards.is_empty() {
                boards.set_board(0, &cards);
            }
        }
        return Ok(());
    }
    if line.starts_with("SECOND Board [") {
        if boards.lens[1] == 0 {
            let cards = parse_cards_in_brackets(line);
            if !cards.is_empty() {
                boards.set_board(1, &cards);
            }
        }
        return Ok(());
    }

    if let Some((sno, tail)) = parse_summary_seat_header(line)? {
        let is_empty_seat = seats
            .iter()
            .find(|s| s.seat_no == sno)
            .is_some_and(|s| s.player_name.is_empty());
        // A nickname itself can contain "won" or "collected", and revealed summary cards must not
        // be attributed before the seat player's identity is established (`R17-P1-08`, `R17-P1-09`).
        let res_after_name = if is_empty_seat {
            Some(tail)
        } else {
            strip_summary_seat_player_name(tail, sno, seats)
        };
        let Some(res_after_name) = res_after_name else {
            if extract_summary_won_amount(tail)?.is_some()
                || tail.contains(" showed [")
                || tail.contains(" mucked [")
            {
                return Err(QuarantineReason::ParseError(format!(
                    "summary seat player mismatch on Seat {sno}"
                )));
            }
            return Ok(());
        };
        // Fill hole cards only AFTER player identity is verified
        if res_after_name.contains("showed [") || res_after_name.contains("mucked [") {
            let cards = parse_cards_in_brackets(res_after_name);
            if !cards.is_empty() {
                if let Some(seat) = seats.iter_mut().find(|s| s.seat_no == sno) {
                    if seat.hole_cards.is_empty() {
                        seat.hole_cards = HoleCards::from_slice(&cards);
                    }
                    if res_after_name.contains("showed [") {
                        seat.showed_hand = true;
                    } else {
                        seat.mucked_hand = true;
                    }
                }
            }
        }
        let payout = if let Some(amt) = extract_summary_won_amount(res_after_name)? {
            if amt < 0 {
                return Err(QuarantineReason::ParseError(format!(
                    "negative summary won amount on Seat {sno}"
                )));
            }
            Some(amt)
        } else {
            let norm_res = pd_model::pot_layers::normalize_summary_ws(res_after_name);
            if let Some((_, amount)) = norm_res.rsplit_once(" collected ") {
                let amt = parse_required_leading_units(amount, "summary collected")?;
                if amt < 0 {
                    return Err(QuarantineReason::ParseError(format!(
                        "negative summary collected amount on Seat {sno}"
                    )));
                }
                Some(amt)
            } else {
                None
            }
        };
        if let Some(amt) = payout {
            summary_collects.push((sno, amt));
        }
        return Ok(());
    }
    Ok(())
}

fn summary_won_kw_at(norm: &str, idx: usize) -> Option<&'static str> {
    if idx > 0
        && norm[..idx]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric())
    {
        return None;
    }
    let rest = &norm[idx..];
    for kw in ["collected", "wins", "won"] {
        if rest.get(..kw.len()).is_some_and(|s| s.eq_ignore_ascii_case(kw)) {
            let after = &rest[kw.len()..];
            if after.starts_with(char::is_whitespace)
                || after.starts_with('(')
                || after.starts_with('[')
                || after.starts_with(':')
            {
                return Some(kw);
            }
        }
    }
    None
}

pub(crate) fn parse_summary_seat_header(
    line: &str,
) -> Result<Option<(u8, &str)>, QuarantineReason> {
    let trimmed = line.trim_start();
    let Some(after_word) = trimmed.strip_prefix("Seat") else {
        return Ok(None);
    };
    let after_seat = after_word.trim_start();
    if after_seat.len() == after_word.len() {
        return Ok(None);
    }
    if let Some((seat_raw, tail)) = after_seat.split_once(':') {
        if let Ok(sno) = seat_raw.trim().parse::<u8>() {
            return Ok(Some((sno, tail)));
        }
        if extract_summary_won_amount(tail)?.is_some()
            || tail.contains(" showed [")
            || tail.contains(" mucked [")
        {
            return Err(QuarantineReason::ParseError(format!(
                "invalid summary seat header `{}`",
                seat_raw.trim()
            )));
        }
        return Ok(None);
    }
    if extract_summary_won_amount(after_seat)?.is_some()
        || after_seat.contains(" showed [")
        || after_seat.contains(" mucked [")
    {
        return Err(QuarantineReason::ParseError(
            "summary seat won line missing `:`".to_string(),
        ));
    }
    Ok(None)
}

fn is_valid_summary_continuation(rest: &str) -> bool {
    let mut s = rest.trim_start();
    while s.starts_with('(') {
        let Some(close) = s.find(')') else {
            return false;
        };
        s = s[close + 1..].trim_start();
    }
    if s.is_empty() || s.starts_with('[') {
        return true;
    }
    let word_len = s
        .bytes()
        .take_while(|b| b.is_ascii_alphabetic() || *b == b'\'' || *b == b'-')
        .count();
    if word_len == 0 {
        return false;
    }
    let word = &s[..word_len];
    if word.eq_ignore_ascii_case("and") {
        return is_valid_summary_continuation(&s[word_len..]);
    }
    [
        "folded", "folds", "mucked", "mucks", "showed", "shows", "won", "wins",
        "collected", "collects", "lost", "did", "didn't", "didnt", "does",
        "doesn't", "doesnt", "sat", "sitting", "sits", "is", "was", "busted",
        "finished", "eliminated", "cashed", "out", "all-in", "called", "calls",
        "checked", "checks", "bet", "bets", "raised", "raises", "posted", "posts",
        "re-entered", "rebought", "knocked", "tied", "split", "took", "claimed",
        "returned", "forfeited", "declined", "accepted", "no",
    ]
    .iter()
    .any(|kw| word.eq_ignore_ascii_case(kw))
}

pub(crate) fn strip_summary_seat_player_name<'a>(
    tail: &'a str,
    expected_seat_no: u8,
    seats: &[RawSeat],
) -> Option<&'a str> {
    let expected = seats.iter().find(|s| s.seat_no == expected_seat_no)?;
    if expected.player_name.is_empty() {
        return None;
    }
    let name_matches_tail = |candidate: &str, allow_punct_boundary: bool| -> Option<&'a str> {
        let check_boundary = |r: &str| {
            r.is_empty()
                || r.starts_with(char::is_whitespace)
                || (allow_punct_boundary
                    && r.starts_with(|c: char| !c.is_alphanumeric() && c != '_'))
        };
        if let Some(after_space) = tail.strip_prefix(' ') {
            if let Some(rest) = after_space.strip_prefix(candidate).filter(|&r| check_boundary(r)) {
                return Some(rest);
            }
        }
        tail.trim_start()
            .strip_prefix(candidate)
            .filter(|&r| check_boundary(r))
    };
    let rest = name_matches_tail(&expected.player_name, false)?;
    for other in seats {
        if other.seat_no != expected_seat_no
            && other.player_name.len() > expected.player_name.len()
            && name_matches_tail(&other.player_name, true).is_some()
        {
            return None;
        }
    }
    if !is_valid_summary_continuation(rest) {
        return None;
    }
    Some(rest)
}

fn is_standalone_currency_prefix(tok: &str) -> bool {
    let t = tok
        .strip_prefix('-')
        .or_else(|| tok.strip_prefix('+'))
        .unwrap_or(tok);
    pd_model::is_standalone_currency_prefix(t)
}

fn is_known_iso_currency(tok: &str) -> bool {
    pd_model::is_known_iso_currency_code(tok)
}

fn strip_optional_trailing_iso_code(s: &str) -> &str {
    let trimmed = s.trim_end();
    if let Some((prefix, last)) = trimmed.rsplit_once(char::is_whitespace) {
        if !prefix.trim().is_empty() && is_known_iso_currency(last) {
            return prefix.trim_end();
        }
    }
    trimmed
}

fn strip_at_most_one_trailing_clause_delim(tok: &str) -> (&str, usize, bool) {
    if let Some(last) = tok.chars().next_back() {
        if matches!(last, ',' | ';' | '|' | '.') {
            let cut = tok.len() - last.len_utf8();
            return (&tok[..cut], cut, true);
        }
    }
    (tok, tok.len(), false)
}

fn next_ws_span(s: &str, from: usize) -> Option<(usize, usize)> {
    let rem = &s[from..];
    let lead = rem.find(|c: char| !c.is_whitespace())?;
    let tok_s = from + lead;
    let tok_len = s[tok_s..]
        .find(char::is_whitespace)
        .unwrap_or(s.len() - tok_s);
    Some((tok_s, tok_s + tok_len))
}

fn is_sign_char(c: char) -> bool {
    matches!(c, '-' | '+' | '\u{2212}' | '\u{2013}' | '\u{2014}')
}

fn token_starts_monetary_or_paren(tok: &str) -> bool {
    let mut t = tok.trim_start();
    if t.starts_with('(') || t.starts_with('[') {
        return true;
    }
    if let Some(ch) = t.chars().next().filter(|&c| is_sign_char(c)) {
        let a = t[ch.len_utf8()..].trim_start();
        if a.is_empty() {
            return false;
        }
        t = a;
    }
    t.chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || pd_model::is_currency_symbol(c))
        || pd_model::is_standalone_currency_prefix(t)
        || pd_model::strip_leading_currency(t).is_some()
}

fn consume_trailing_currency_or_iso(norm: &str, mut end: usize, has_curr: bool) -> usize {
    let mut saw_iso = false;
    if !has_curr {
        if let Some((ns, ne)) = next_ws_span(norm, end) {
            let (n_tok, n_clean_len, st) = strip_at_most_one_trailing_clause_delim(&norm[ns..ne]);
            if is_standalone_currency_prefix(n_tok) {
                end = ns + n_clean_len;
                if st {
                    return end;
                }
            } else if is_known_iso_currency(n_tok) {
                end = ns + n_clean_len;
                saw_iso = true;
                if st {
                    return end;
                }
            }
        }
    }
    if !saw_iso {
        if let Some((ns, ne)) = next_ws_span(norm, end) {
            let (n_tok, n_clean_len, _) = strip_at_most_one_trailing_clause_delim(&norm[ns..ne]);
            if is_known_iso_currency(n_tok) {
                end = ns + n_clean_len;
            }
        }
    }
    end
}

fn parse_direct_monetary_or_paren_amount(
    norm: &str,
    start: usize,
) -> Result<Option<(Units, usize)>, QuarantineReason> {
    let after_ws = norm[start..].trim_start();
    let after_trim = norm.len() - after_ws.len();
    for (open_ch, close_ch) in [('(', ')'), ('[', ']')] {
        if let Some(in_delim) = after_ws.strip_prefix(open_ch) {
            let Some(close) = in_delim.find(close_ch) else {
                return Err(QuarantineReason::ParseError(format!(
                    "summary won `{open_ch}` missing closing `{close_ch}`"
                )));
            };
            let inner_raw = in_delim[..close].trim();
            let inner_norm = strip_optional_trailing_iso_code(inner_raw);
            let amt = parse_units(inner_norm).ok_or_else(|| {
                QuarantineReason::ParseError(format!(
                    "summary won: invalid enclosed amount `{inner_raw}`"
                ))
            })?;
            if amt < 0 {
                return Err(QuarantineReason::ParseError(format!(
                    "summary won: negative enclosed amount `{inner_raw}`"
                )));
            }
            let close_end = after_trim + 1 + close + 1;
            let has_curr = slice_has_currency_marker(inner_raw);
            let next_i = consume_trailing_currency_or_iso(norm, close_end, has_curr);
            return Ok(Some((amt, next_i)));
        }
    }
    if !token_starts_monetary_or_paren(after_ws) {
        return Ok(None);
    }
    let Some((t0_s, t0_e)) = next_ws_span(after_ws, 0) else {
        return Ok(None);
    };
    let raw0 = &after_ws[t0_s..t0_e];
    let (tok0, tok0_clean_len, mut stopped) = strip_at_most_one_trailing_clause_delim(raw0);
    let mut end = t0_s + tok0_clean_len;
    let mut buf = if let Some(first) = tok0.chars().next().filter(|&c| is_sign_char(c)) {
        let sign_c = if first == '+' { '+' } else { '-' };
        format!("{sign_c}{}", &tok0[first.len_utf8()..])
    } else {
        String::from(tok0)
    };
    if matches!(buf.as_str(), "-" | "+") {
        if stopped {
            return Err(QuarantineReason::ParseError(format!(
                "summary won: dangling sign `{raw0}`"
            )));
        }
        let Some((t1_s, t1_e)) = next_ws_span(after_ws, end) else {
            return Err(QuarantineReason::ParseError(format!(
                "summary won: missing amount after sign `{raw0}`"
            )));
        };
        let raw1 = &after_ws[t1_s..t1_e];
        let (tok1, tok1_clean_len, st1) = strip_at_most_one_trailing_clause_delim(raw1);
        buf.push_str(tok1);
        end = t1_s + tok1_clean_len;
        stopped = st1;
    }
    let mut has_decimal_or_trailing_curr = buf.contains('.')
        || buf
            .rsplit_once(',')
            .is_some_and(|(_, frac)| {
                let dlen = frac
                    .bytes()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                dlen > 0 && dlen <= 2
            })
        || buf
            .trim_end()
            .chars()
            .next_back()
            .is_some_and(pd_model::is_currency_symbol);

    if is_standalone_currency_prefix(&buf) {
        if stopped {
            return Err(QuarantineReason::ParseError(format!(
                "summary won: dangling currency prefix `{buf}`"
            )));
        }
        let Some((t1_s, t1_e)) = next_ws_span(after_ws, end) else {
            return Err(QuarantineReason::ParseError(format!(
                "summary won: missing amount after currency `{buf}`"
            )));
        };
        let (tok1, tok1_clean_len, st1) = strip_at_most_one_trailing_clause_delim(&after_ws[t1_s..t1_e]);
        buf.push(' ');
        buf.push_str(tok1);
        end = t1_s + tok1_clean_len;
        stopped = st1;
        has_decimal_or_trailing_curr = buf.contains('.')
            || buf
                .rsplit_once(',')
                .is_some_and(|(_, frac)| {
                    let dlen = frac.bytes().take_while(|b| b.is_ascii_digit()).count();
                    dlen > 0 && dlen <= 2
                })
            || buf
                .trim_end()
                .chars()
                .next_back()
                .is_some_and(pd_model::is_currency_symbol);
    }

    while !stopped && !has_decimal_or_trailing_curr {
        let Some((ns, ne)) = next_ws_span(after_ws, end) else {
            break;
        };
        let (n_tok, n_clean_len, st) = strip_at_most_one_trailing_clause_delim(&after_ws[ns..ne]);
        if !n_tok.is_empty() && n_tok.bytes().all(|b| b.is_ascii_digit()) {
            if n_tok.len() != 3 {
                return Err(QuarantineReason::ParseError(format!(
                    "summary won: malformed spaced digit group `{n_tok}` after `{buf}`"
                )));
            }
            buf.push(' ');
            buf.push_str(n_tok);
            end = ns + n_clean_len;
            stopped = st;
            continue;
        }
        let d_len = n_tok.bytes().take_while(|b| b.is_ascii_digit()).count();
        if d_len > 0 {
            let after_d = &n_tok[d_len..];
            let valid_group_tail = d_len == 3
                && !after_d.is_empty()
                && (after_d.chars().all(pd_model::is_currency_symbol)
                    || after_d.starts_with('.')
                    || after_d.starts_with(','));
            if valid_group_tail {
                buf.push(' ');
                buf.push_str(n_tok);
                end = ns + n_clean_len;
                stopped = st;
                has_decimal_or_trailing_curr = true;
                continue;
            }
            return Err(QuarantineReason::ParseError(format!(
                "summary won: malformed spaced numeric suffix `{n_tok}` after `{buf}`"
            )));
        }
        break;
    }

    if !stopped {
        end = consume_trailing_currency_or_iso(after_ws, end, slice_has_currency_marker(&buf));
    }
    let abs_end = after_trim + end;
    let rem_after_amt = norm[abs_end..].trim_start();
    if let Some((ns, ne)) = next_ws_span(rem_after_amt, 0) {
        let next_tok = &rem_after_amt[ns..ne];
        if token_starts_monetary_or_paren(next_tok) {
            if next_tok.starts_with('(') {
                if let Some(c) = next_tok.find(')') {
                    if token_starts_monetary_or_paren(next_tok[1..c].trim()) {
                        return Err(QuarantineReason::ParseError(format!(
                            "summary won: unexpected secondary amount `{next_tok}` after `{buf}`"
                        )));
                    }
                }
            } else {
                return Err(QuarantineReason::ParseError(format!(
                    "summary won: unexpected secondary amount `{next_tok}` after `{buf}`"
                )));
            }
        }
    }

    let amt = parse_units(&buf).ok_or_else(|| {
        QuarantineReason::ParseError(format!("summary won: invalid amount `{buf}`"))
    })?;
    if amt < 0 {
        return Err(QuarantineReason::ParseError(format!(
            "summary won: negative amount `{buf}`"
        )));
    }
    Ok(Some((amt, abs_end)))
}

fn is_negated_won_kw(norm: &str, pos: usize) -> bool {
    let before = norm[..pos].trim_end();
    let prev = before
        .split_whitespace()
        .next_back()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(prev.as_str(), "not" | "never" | "didn't" | "didnt" | "no")
}

fn token_clean_lo(tok: &str) -> String {
    tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':' | '|' | '.'))
        .to_ascii_lowercase()
}

fn is_clause_stop_word(lo: &str) -> bool {
    matches!(
        lo,
        "with" | "lost" | "folded" | "mucked" | "showed" | "shows" | "did" | "didn't" | "didnt"
            | "not" | "won" | "collected"
    )
}

fn scan_won_clause_amount(
    norm: &str,
    clause_start: usize,
) -> Result<Option<(Units, usize)>, QuarantineReason> {
    if let Some(direct) = parse_direct_monetary_or_paren_amount(norm, clause_start)? {
        return Ok(Some(direct));
    }
    let mut scan = clause_start;
    while scan < norm.len() {
        let s = norm[scan..].trim_start();
        if s.is_empty() || s.starts_with(';') || s.starts_with('|') || s.starts_with('.') {
            break;
        }
        let s_off = norm.len() - s.len();
        if let Some(in_paren) = s.strip_prefix('(') {
            let Some(close) = in_paren.find(')') else {
                return Err(QuarantineReason::ParseError(
                    "summary won `(` missing closing parenthesis".to_string(),
                ));
            };
            let inner = in_paren[..close].trim();
            if token_starts_monetary_or_paren(inner) {
                return parse_direct_monetary_or_paren_amount(norm, s_off);
            }
            scan = s_off + 1 + close + 1;
            continue;
        }
        if token_starts_monetary_or_paren(s) {
            let tok = s.split_whitespace().next().unwrap_or("");
            let tc = token_clean_lo(tok);
            let is_ordinal = tc.ends_with("st")
                || tc.ends_with("nd")
                || tc.ends_with("rd")
                || tc.ends_with("th");
            if is_ordinal {
                scan = s_off + tok.len();
                continue;
            }
            return parse_direct_monetary_or_paren_amount(norm, s_off);
        }
        let Some(tok) = s.split_whitespace().next() else {
            break;
        };
        let tok_clean = token_clean_lo(tok);
        if is_clause_stop_word(&tok_clean) {
            break;
        }
        if matches!(tok_clean.as_str(), "board" | "pot" | "side-pot" | "main-pot") {
            let after_tok = &norm[s_off + tok.len()..];
            let after_ws = after_tok.trim_start();
            if let Some(next_tok) = after_ws.split_whitespace().next() {
                let nc = token_clean_lo(next_tok);
                let is_small_idx = !nc.is_empty()
                    && nc.len() == 1
                    && nc.bytes().all(|b| b.is_ascii_digit())
                    && (tok_clean == "board"
                        || after_ws[next_tok.len()..].trim_start().starts_with('(')
                        || !after_ws[next_tok.len()..].trim_start().is_empty());
                if is_small_idx {
                    scan = (norm.len() - after_ws.len()) + next_tok.len();
                    continue;
                }
            }
        }
        scan = s_off + tok.len();
    }
    Ok(None)
}

pub fn extract_summary_won_amount(tail: &str) -> Result<Option<Units>, QuarantineReason> {
    let norm = pd_model::pot_layers::normalize_summary_ws(tail);
    let mut sum: i128 = 0;
    let mut found = false;
    let mut i: usize = 0;
    let mut last_won_end: usize = 0;
    while i < norm.len() {
        let Some((rel_pos, kw)) = norm[i..]
            .char_indices()
            .find_map(|(off, _)| summary_won_kw_at(&norm, i + off).map(|k| (off, k)))
        else {
            break;
        };
        let pos = i + rel_pos;
        let after_kw = pos + kw.len();
        if is_negated_won_kw(&norm, pos) {
            i = after_kw;
            continue;
        }
        let after_colon = norm[after_kw..].trim_start();
        let after_ws = if let Some(after_c) = after_colon.strip_prefix(':') {
            after_c.trim_start()
        } else {
            after_colon
        };
        let after_trim = after_kw + (norm[after_kw..].len() - after_ws.len());
        if let Some((amt, next_i)) = scan_won_clause_amount(&norm, after_trim)? {
            sum = sum
                .checked_add(amt as i128)
                .ok_or_else(|| QuarantineReason::ParseError("summary won overflow".to_string()))?;
            found = true;
            i = next_i;
            last_won_end = i;
        } else {
            i = after_trim.max(after_kw + 1);
            continue;
        }

        // Handle chained pot clauses without repeating `won`, skipping optional pot/board prepositional
        // qualifiers like `from the main pot` before `,`/conjunctions (`R17-P1-11`).
        loop {
            while let Some((ns, ne)) = next_ws_span(&norm, i) {
                let raw_tok = &norm[ns..ne];
                let (clean_tok, clean_len, has_delim) =
                    strip_at_most_one_trailing_clause_delim(raw_tok);
                let lo = token_clean_lo(clean_tok);
                let is_prep_or_pot = matches!(
                    lo.as_str(),
                    "from" | "the" | "main" | "side" | "pot" | "main-pot" | "side-pot" | "board"
                        | "on" | "in" | "at" | "hi" | "lo" | "high" | "low" | "split"
                ) || lo.strip_prefix("pot-").is_some()
                    || lo.strip_prefix("pot#").is_some()
                    || lo.strip_prefix("side-pot-").is_some()
                    || (clean_tok.len() <= 2 && clean_tok.bytes().all(|b| b.is_ascii_digit()));
                if is_prep_or_pot && !raw_tok.contains('(') && !raw_tok.contains('[') {
                    i = ns + clean_len;
                    last_won_end = i;
                    if has_delim {
                        break;
                    }
                    continue;
                }
                break;
            }
            let rem = norm[i..].trim_start();
            let after_conj = if let Some(word_len) = ["and", "plus"]
                .iter()
                .find_map(|kw| {
                    rem.as_bytes()
                        .get(..kw.len())
                        .filter(|head| head.eq_ignore_ascii_case(kw.as_bytes()))
                        .and_then(|_| {
                            rem.as_bytes()
                                .get(kw.len())
                                .filter(|b| b.is_ascii_whitespace())
                                .map(|_| kw.len())
                        })
                }) {
                rem[word_len..].trim_start()
            } else if let Some(r) = rem
                .strip_prefix(',')
                .or_else(|| rem.strip_prefix('+'))
                .or_else(|| rem.strip_prefix('&'))
            {
                r.trim_start()
            } else {
                break;
            };
            let conj_off = norm.len() - after_conj.len();
            if summary_won_kw_at(&norm, conj_off).is_some() {
                break;
            }
            if let Some((amt, next_i)) = scan_won_clause_amount(&norm, conj_off)? {
                sum = sum.checked_add(amt as i128).ok_or_else(|| {
                    QuarantineReason::ParseError("summary won overflow".to_string())
                })?;
                i = next_i;
                last_won_end = i;
            } else {
                break;
            }
        }
    }
    if !found {
        return Ok(None);
    }
    // Reject smuggled summary tail after the final won/collected clause (`| Rake 999`, `| Total pot 999`, extra currency).
    let unconsumed_tail = norm[last_won_end..].trim();
    if !unconsumed_tail.is_empty() {
        let u_lo = unconsumed_tail.to_ascii_lowercase();
        if unconsumed_tail.contains('|')
            || slice_has_currency_marker(unconsumed_tail)
            || crate::group_a::ps_common::contains_ascii_ci(&u_lo, b"total pot")
            || u_lo
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| matches!(w, "rake" | "splash" | "jackpot"))
        {
            return Err(QuarantineReason::ParseError(format!(
                "summary won contains unexpected trailing monetary clause `{unconsumed_tail}`"
            )));
        }
    }
    let total = Units::try_from(sum)
        .map_err(|_| QuarantineReason::ParseError("summary won overflow".to_string()))?;
    Ok(Some(total))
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

pub(crate) fn compute_put_and_returned(
    seats: &[RawSeat],
    events: &[RawEvent],
) -> Result<(Vec<Units>, Units, Units), QuarantineReason> {
    let n = seats.len();
    let mut seat_to_idx = [0xFFu8; 32];
    for (i, s) in seats.iter().enumerate() {
        if (s.seat_no as usize) < seat_to_idx.len() {
            seat_to_idx[s.seat_no as usize] = i as u8;
        }
    }
    let mut stacks: Vec<Units> = seats.iter().map(|s| s.starting_stack.max(0)).collect();
    let mut put_i: Vec<i128> = vec![0; n];
    let mut street_bet: Vec<Units> = vec![0; n];
    let mut cur_street = Street::Preflop;
    let mut max_bet: Units = 0;
    let mut total_returned_i: i128 = 0;

    for ev in events {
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
                put_i[idx] += add as i128;
            }
            ActionKind::PostSb
            | ActionKind::PostBb
            | ActionKind::PostStraddle
            | ActionKind::PostAutoAllin => {
                let add = ev.amount.max(0).min(stacks[idx]);
                stacks[idx] -= add;
                put_i[idx] += add as i128;
                street_bet[idx] += add;
                if street_bet[idx] > max_bet {
                    max_bet = street_bet[idx];
                }
            }
            ActionKind::Call => {
                let to_call = (max_bet - street_bet[idx]).max(0);
                let req = if ev.amount > 0 { ev.amount } else { to_call };
                let add = req.min(stacks[idx]);
                stacks[idx] -= add;
                put_i[idx] += add as i128;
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
                put_i[idx] += add as i128;
                street_bet[idx] += add;
                if street_bet[idx] > max_bet {
                    max_bet = street_bet[idx];
                }
            }
            ActionKind::UncalledReturn => {
                let ret = ev.amount.max(0);
                stacks[idx] = stacks[idx].saturating_add(ret);
                street_bet[idx] = (street_bet[idx] - ret).max(0);
                total_returned_i += ret as i128;
            }
            _ => {}
        }
    }

    let mut put_per_seat = Vec::with_capacity(n);
    let mut total_put_i: i128 = 0;
    for &p in &put_i {
        if p < 0 || p > i64::MAX as i128 {
            return Err(QuarantineReason::ParseError("monetary sum overflow".to_string()));
        }
        total_put_i += p;
        put_per_seat.push(p as Units);
    }
    if total_put_i < 0
        || total_put_i > i64::MAX as i128
        || total_returned_i < 0
        || total_returned_i > i64::MAX as i128
        || (total_put_i - total_returned_i) < i64::MIN as i128
        || (total_put_i - total_returned_i) > i64::MAX as i128
    {
        return Err(QuarantineReason::ParseError("monetary sum overflow".to_string()));
    }
    Ok((put_per_seat, total_put_i as Units, total_returned_i as Units))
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

    let total_put: i128 = put.iter().map(|&v| v as i128).sum();
    let imbalance = total_put - (total_col as i128) - (total_fees as i128);
    let tol = 100i128.max((bb_units as i128) / 100);
    if imbalance <= tol || imbalance > i64::MAX as i128 {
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
    if back > 0 && !folded[top1] && ((back as i128) - imbalance).abs() <= tol {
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

/// Party and Winamax print `(stack, bounty)` with commas inside either amount.
/// Prefer an explicit boundary, e.g. `1,250,$2,50 bounty` or `0,75€,1,25€ bounty`.
pub(super) fn split_stack_bounty(inside: &str) -> (&str, Option<&str>) {
    use crate::group_a::ps_common::contains_ascii_ci;

    let Some((first, rest)) = inside.split_once(',') else {
        return (inside, None);
    };
    let boundary = |c: char| c.is_whitespace() || pd_model::is_currency_symbol(c);
    for (i, _) in inside.match_indices(',') {
        let (stack, tail) = (&inside[..i], &inside[i + 1..]);
        if stack.ends_with(boundary) || tail.starts_with(boundary) {
            return (stack, Some(tail));
        }
    }
    // Older numeric-only bounty fields have neither spaces nor currency signs.
    if contains_ascii_ci(rest, b"bounty") || contains_ascii_ci(rest, b"ko") {
        (first, Some(rest))
    } else {
        (inside, None)
    }
}

#[cfg(test)]
mod short_deck_button_blind_tests {
    use super::*;

    #[test]
    fn pokerdom_6plus_parses_button_blind_and_assigns_btn_positions() {
        let hand_txt = "\
PokerStars Hand #2848874373: Tournament #66451363221, ₽900+₽450+₽150 RUB 6+ Hold'em No Limit - Level I (0/100) - 2026/08/26 16:02:37 UTC
Table 'PDOM_66451363221 10' 6-max Seat #3 is the button
Seat 1: lev_altay (15000 in chips, ₽450 bounty)
Seat 2: bar_suk74 (22760 in chips, ₽450 bounty)
Seat 3: rudoy (11570 in chips, ₽450 bounty)
Seat 4: radolvap8217 (14800 in chips, ₽450 bounty)
Seat 5: ludowoman (14600 in chips, ₽450 bounty)
Seat 6: overtime13 (11570 in chips, ₽450 bounty)
lev_altay: posts the ante 100
bar_suk74: posts the ante 100
rudoy: posts the ante 100
radolvap8217: posts the ante 100
ludowoman: posts the ante 100
overtime13: posts the ante 100
rudoy: posts the button blind 100
*** HOLE CARDS ***
Dealt to lev_altay [9h 6h]
radolvap8217: folds
ludowoman: raises 100 to 200
overtime13: raises 600 to 800
lev_altay: calls 800
bar_suk74: folds
rudoy: folds
ludowoman: calls 600
*** FLOP *** [7h Kh 7c]
ludowoman: checks
overtime13: bets 1023
lev_altay: raises 13077 to 14100 and is all-in
ludowoman: folds
overtime13: calls 9647 and is all-in
Uncalled bet (3430) returned to lev_altay
*** TURN *** [7h Kh 7c] [6s]
*** RIVER *** [7h Kh 7c 6s] [Tc]
*** SHOW DOWN ***
lev_altay: shows [9h 6h] (two pair, Sevens and Sixes)
overtime13: shows [Ad Ks] (two pair, Kings and Sevens)
overtime13 collected 24440 from pot
*** SUMMARY ***
Total pot 24440 | Rake 0
Board [7h Kh 7c 6s Tc]
Seat 1: lev_altay showed [9h 6h] and lost with two pair, Sevens and Sixes
Seat 2: bar_suk74 folded before Flop (didn't bet)
Seat 3: rudoy (button) folded before Flop
Seat 4: radolvap8217 folded before Flop (didn't bet)
Seat 5: ludowoman folded on the Flop
Seat 6: overtime13 showed [Ad Ks] and won (24440) with two pair, Kings and Sevens";
        let raw = parse_ps_like_hand(
            hand_txt,
            Room::Pokerdom,
            PsLikeOptions::default(),
        )
        .expect("PokerDom 6+ hand must parse with balanced button blind");
        assert_eq!(raw.game_type, GameType::ShortDeck);
        assert_eq!(raw.sb_units, 0);
        assert_eq!(raw.bb_units, 100 * UNIT_SCALE);
        assert!(
            raw.events
                .iter()
                .any(|e| e.actor_seat == 3 && e.action == ActionKind::PostBb && e.amount == 100 * UNIT_SCALE),
            "BTN must emit PostBb for button blind"
        );
    }
}
