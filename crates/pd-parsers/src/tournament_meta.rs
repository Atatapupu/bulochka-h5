//! Canonical tournament buy-in, currency, and format classification shared across all parsers
//! and the in-place `.pddb` header migration (`Database::backfill_hand_headers`).

use std::borrow::Cow;

use crate::group_a::ps_common::{parse_ps_seat_line, parse_ps_table_line};
use crate::group_b::common::{extract_table_name, parse_timestamp_utc};
use crate::group_b::winamax::extract_winamax_hand_id;
use pd_model::{
    compute_tournament_hash, hand_flags, parse_units, winamax_tournament_id, Currency,
    GameFormat, HandRec, Room, UNIT_SCALE,
};
use serde::{Deserialize, Serialize};

/// Parsed tournament buy-in metadata.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ParsedBuyin {
    pub buyin_cents: i32,
    pub bounty_pool_cents: i32,
    pub currency: Currency,
    pub known: bool,
}

impl ParsedBuyin {
    pub const UNKNOWN: Self = Self {
        buyin_cents: 0,
        bounty_pool_cents: 0,
        currency: Currency::Chips,
        known: false,
    };
}

/// Fast-path UTF-8 mojibake repair for currency symbols (`Â¥` -> `¥`, `â‚¬` -> `€`, `Â£` -> `£`).
/// Returns `Cow::Borrowed` with zero allocation on clean ASCII/UTF-8 headers.
#[inline]
pub fn normalize_currency_mojibake(s: &str) -> Cow<'_, str> {
    if !s.contains('Â') && !s.contains('â') {
        return Cow::Borrowed(s);
    }
    let out = s
        .replace("â‚¬", "€")
        .replace("Â¥", "¥")
        .replace("Â£", "£");
    Cow::Owned(out)
}

/// Map explicit XML/API currency codes (`EUR`, `CNY`, `RUB`, ...) to [`Currency`].
pub fn currency_from_code(s: &str) -> Currency {
    match s.trim().to_ascii_uppercase().as_str() {
        "USD" | "$" | "US$" => Currency::Usd,
        "USDT" | "CPCC" | "₮" => Currency::Usdt,
        "EUR" | "€" => Currency::Eur,
        "GBP" | "£" => Currency::Gbp,
        "CNY" | "RMB" | "¥" | "￥" => Currency::Cny,
        "CAD" | "C$" | "CA$" => Currency::Cad,
        "BRL" | "R$" => Currency::Brl,
        "RUB" | "RUR" | "₽" => Currency::Rub,
        _ => Currency::Chips,
    }
}

fn detect_symbol_currency(s: &str) -> Option<Currency> {
    if s.contains('₮') {
        return Some(Currency::Usdt);
    }
    if s.contains('¥') || s.contains('￥') {
        return Some(Currency::Cny);
    }
    if s.contains('€') {
        return Some(Currency::Eur);
    }
    if s.contains('£') {
        return Some(Currency::Gbp);
    }
    if s.contains('₽') {
        return Some(Currency::Rub);
    }
    let mut dollar = None;
    for (i, _) in s.match_indices('$') {
        match &s.as_bytes()[..i] {
            [.., b'r' | b'R'] => return Some(Currency::Brl),
            [.., b'c' | b'C'] | [.., b'c' | b'C', b'a' | b'A'] => dollar = Some(Currency::Cad),
            _ if dollar.is_none() => dollar = Some(Currency::Usd),
            _ => {}
        }
    }
    dollar
}

fn detect_iso_currency(s: &str) -> Option<Currency> {
    // Match the same ASCII word boundaries as has_word_ci. USDT and CPCC
    // also match inside a word. Priority is independent of token order.
    let mut best = None;
    for word in s.as_bytes().split(|b| !b.is_ascii_alphanumeric()) {
        let [a, b, c] = word else {
            if word.windows(4).any(|w| {
                w.eq_ignore_ascii_case(b"USDT") || w.eq_ignore_ascii_case(b"CPCC")
            }) {
                return Some(Currency::Usdt);
            }
            continue;
        };
        let code = [a.to_ascii_uppercase(), b.to_ascii_uppercase(), c.to_ascii_uppercase()];
        let candidate = match &code {
            b"CNY" | b"RMB" => (0, Currency::Cny),
            b"EUR" => (1, Currency::Eur),
            b"GBP" => (2, Currency::Gbp),
            b"RUB" | b"RUR" => (3, Currency::Rub),
            b"BRL" => (4, Currency::Brl),
            b"CAD" => (5, Currency::Cad),
            b"USD" => (6, Currency::Usd),
            _ => continue,
        };
        if best.is_none_or(|(rank, _)| candidate.0 < rank) {
            best = Some(candidate);
        }
    }
    best.map(|(_, currency)| currency)
}

#[inline]
fn resolve_buyin_currency(
    iso: Option<Currency>,
    sym: Option<Currency>,
    default_cur: Currency,
) -> Currency {
    match (iso, sym) {
        // Explicit ISO disambiguates bare `$` (`$10+$1 CAD` -> CAD) or supplies currency when no symbol exists.
        // Never let a converter's trailing `USD` (e.g. GG->PS `¥843.60+¥44.40 USD`) or title text clobber
        // unambiguous non-USD symbols (`¥`, `€`, `£`, `₽`, `₮`, `R$`, `CA$`/`C$`).
        (Some(iso_c), Some(sym_c)) => {
            if sym_c == Currency::Usd || sym_c == Currency::Chips {
                iso_c
            } else {
                sym_c
            }
        }
        (Some(iso_c), None) => iso_c,
        (None, Some(sym_c)) => sym_c,
        (None, None) => default_cur,
    }
}

#[inline]
fn token_has_unlisted_currency_marker(tok: &str) -> bool {
    if tok
        .chars()
        .any(|c| pd_model::is_currency_symbol(c) && !pd_model::is_listed_currency_symbol(c))
    {
        return true;
    }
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
        if pd_model::is_unlisted_iso_currency_upper(pfx) {
            return true;
        }
    }
    if let Some((_, sfx)) = pd_model::strip_trailing_currency(tok) {
        if matches!(sfx, "zł" | "Kč" | "kr." | "kr" | "Ft" | "lei" | "лв." | "лв" | "Fr.") {
            return true;
        }
    }
    pd_model::is_unlisted_iso_currency_upper(tok)
}

#[inline]
fn token_has_currency_marker(tok: &str) -> bool {
    tok.chars().any(pd_model::is_currency_symbol)
        || pd_model::is_known_iso_currency_code(tok)
        || pd_model::strip_leading_currency(tok).is_some()
        || pd_model::strip_trailing_currency(tok).is_some()
}

#[inline]
fn is_unsupported_iso_code(code: &str) -> bool {
    code.len() >= 3
        && code.bytes().all(|b| b.is_ascii_alphabetic())
        && detect_iso_currency(code).is_none()
        && pd_model::is_known_iso_currency_code(code)
}

#[inline]
fn has_glued_unsupported_iso(clean_tok: &str) -> bool {
    let b = clean_tok.as_bytes();
    if b.len() < 4 {
        return false;
    }
    let tail = &b[b.len() - 3..];
    b[b.len() - 4].is_ascii_digit()
        && tail.iter().all(|c| c.is_ascii_alphabetic())
        && std::str::from_utf8(tail).is_ok_and(is_unsupported_iso_code)
}

#[inline]
pub(crate) fn has_word_ci(lower: &str, word: &str) -> bool {
    let b = lower.as_bytes();
    let wb = word.as_bytes();
    if wb.is_empty() {
        return false;
    }
    lower.match_indices(word).any(|(i, _)| {
        let before = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        let end = i + wb.len();
        let after = end >= b.len() || !b[end].is_ascii_alphanumeric();
        before && after
    })
}

#[inline]
pub(crate) fn has_ko_word(lower: &str) -> bool {
    let b = lower.as_bytes();
    lower.match_indices("ko").any(|(i, _)| {
        let rest = &b[i + 2..];
        let rest = rest.strip_prefix(b"s").unwrap_or(rest);
        (i == 0 || !b[i - 1].is_ascii_alphanumeric())
            && rest.first().is_none_or(|c| !c.is_ascii_alphabetic())
    })
}

#[inline]
pub(crate) fn has_step_digit(lo: &str) -> bool {
    lo.match_indices("step").any(|(i, _)| {
        let b = lo.as_bytes();
        let before = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        let after = b[i + 4..]
            .iter()
            .find(|c| !c.is_ascii_whitespace() && !matches!(**c, b'-' | b':' | b'[' | b'(' | b'#'))
            .is_some_and(|c| c.is_ascii_digit());
        before && after
    })
}

/// Shared satellite marker predicate used by title classification, buy-in target stripping,
/// and source filename/path format hints.
#[inline]
pub(crate) fn has_satellite_marker(lo: &str, raw: &str) -> bool {
    lo.contains("satellite")
        || lo.contains("qualifier")
        || lo.contains("mega to ")
        || lo.contains("mega_to")
        || lo.contains("mega step")
        || lo.contains("step to ")
        || lo.contains("sat to ")
        || lo.contains("sat_to")
        || lo.contains("express: step")
        || lo.contains("sub-sat")
        || lo.contains("seat to ")
        || lo.contains("seats to ")
        || lo.contains("seat_to")
        || lo.contains("seats_to")
        || lo.contains("ticket to ")
        || lo.contains("tickets to ")
        || lo.contains("ticket_to")
        || lo.contains("tickets_to")
        || has_step_digit(lo)
        || raw.contains("Сателлит")
        || raw.contains("сателлит")
        || raw.contains("Степ ")
        || raw.contains("степ ")
}

/// Split the fragment immediately after `Tournament #` at the end of the ID.
/// The comma after the ID is optional. Later commas may be part of an amount.
pub(crate) fn split_tournament_header(after_hash: &str) -> (&str, &str) {
    let text = after_hash.trim_start();
    let end = text
        .find(|c: char| c == ',' || c == ':' || c.is_whitespace())
        .unwrap_or(text.len());
    (&text[..end], text[end..].trim_start_matches([',', ':']))
}

/// Cut trailing game / level / table suffixes off a tournament header slice so blinds `(500/1000)`
/// never interfere with buy-in parsing.
pub fn trim_title_at_game_or_level(s: &str) -> &str {
    let mut end = s.len();
    for pat in [
        " Hold'em",
        " Holdem",
        " Omaha",
        " Short Deck",
        " 6+",
        " - Level",
        " - Table",
    ] {
        if let Some(pos) = s.find(pat) {
            // `6+0.60 USD` is an additive price, `6+ Hold'em` a game label.
            if pat == " 6+" && s[pos + pat.len()..].starts_with(|c: char| c.is_ascii_digit()) {
                continue;
            }
            if pos < end {
                end = pos;
            }
        }
    }
    s[..end].trim()
}

fn split_before_satellite_target(s: &str) -> (&str, bool) {
    let lo = s.to_ascii_lowercase();
    for marker in [" to ", " -> "] {
        if let Some(pos) = lo.find(marker) {
            return (&s[..pos], true);
        }
    }
    // UTF-8 Cyrillic `" к "` (`Satellite к Кубку...`)
    if let Some(pos) = s.find(" к ") {
        return (&s[..pos], true);
    }
    (s, false)
}

fn is_multiplier_token(tok: &str) -> bool {
    let clean = tok.trim_matches(|c: char| matches!(c, ',' | '(' | ')' | '[' | ']' | ':'));
    clean.len() >= 2
        && clean.ends_with(['x', 'X'])
        && clean[..clean.len() - 1]
            .chars()
            .all(|c| c.is_ascii_digit())
}

fn is_prize_qualifier_token(tok: &str) -> bool {
    let clean = tok
        .trim_matches(|c: char| matches!(c, ',' | ')' | '(' | '[' | ']' | ':' | '.' | '!'))
        .to_ascii_lowercase();
    matches!(
        clean.as_str(),
        "gtd"
            | "guaranteed"
            | "for"
            | "added"
            | "seats"
            | "seat"
            | "tickets"
            | "ticket"
            | "prize"
            | "prizepool"
    ) || clean == "бонус"
        || clean == "бонусами"
        || clean == "билет"
        || clean == "билета"
        || clean == "билетов"
        || clean == "мест"
        || clean == "места"
        || clean == "место"
}

fn amount_delimiter(c: char) -> bool {
    matches!(c, ',' | ')' | '(' | '[' | ']' | ':' | '"' | '\'')
}

fn clean_amount_token(tok: &str) -> &str {
    tok.trim_matches(amount_delimiter)
}

/// Converters sometimes glue only part of an additive price (`$15+$15 + $3`).
/// Join only monetary terms, leaving game labels like `6+ Hold'em` alone.
fn compact_price_spacing(s: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut start = 0;
    for (pos, _) in s.match_indices('+') {
        let left = s[..pos].trim_end();
        let right = s[pos + 1..].trim_start();
        if left.len() + 1 + right.len() == s.len() {
            continue;
        }
        let boundary = |c: char| c == '+' || c.is_whitespace();
        let lhs = left.rsplit(boundary).next().unwrap_or("");
        let rhs = right.split(boundary).next().unwrap_or("");
        // Leave individually wrapped terms like `($10) + ($1)` to the
        // spaced expression parser: their inner delimiters must survive.
        if parse_units(lhs.trim_start_matches(amount_delimiter)).is_none()
            || parse_units(rhs.trim_end_matches(amount_delimiter)).is_none()
        {
            continue;
        }
        out.push_str(&s[start..left.len()]);
        out.push('+');
        start = s.len() - right.len();
    }
    if start == 0 {
        return Cow::Borrowed(s);
    }
    out.push_str(&s[start..]);
    Cow::Owned(out)
}

#[derive(Clone, Copy)]
enum AmountParse {
    Matched(ParsedBuyin),
    // A price was present, but its currency or value cannot be represented.
    // Do not fall back to another number in the same title.
    Unsupported,
    None,
}

fn additive_buyin(parts: &[i64], currency: Currency) -> AmountParse {
    // Each part is a non-negative amount in cents. Both supported orderings
    // have the prize first and the bounty in one of the remaining positions.
    let Some(buyin_cents) = parts
        .iter()
        .try_fold(0i64, |acc, &v| acc.checked_add(v))
        .and_then(|s| i32::try_from(s).ok())
    else {
        return AmountParse::Unsupported;
    };
    let bounty = match parts {
        [prize, fee, bounty] if prize == bounty && fee < prize => *bounty,
        [_, bounty, _] => *bounty,
        _ => 0,
    };
    AmountParse::Matched(ParsedBuyin {
        buyin_cents,
        bounty_pool_cents: bounty as i32,
        currency,
        known: true,
    })
}

fn detect_uniform_symbol_currency(parts: &[&str]) -> std::result::Result<Option<Currency>, ()> {
    let mut found: Option<Currency> = None;
    for p in parts {
        if let Some(c) = detect_symbol_currency(p) {
            if let Some(prev) = found {
                if c != prev {
                    return Err(());
                }
            } else {
                found = Some(c);
            }
        }
    }
    Ok(found)
}

fn parse_additive_sequence(
    toks: &[&str],
    default_cur: Currency,
    allow_bare_numbers: bool,
) -> AmountParse {
    // 1. Check glued tokens containing '+' (`$4.90+$4.90+$1.20`, `9€+9€+2€`, `10+1`)
    for (idx, &raw_tok) in toks.iter().enumerate() {
        let clean = clean_amount_token(raw_tok);
        if !clean.contains('+') || clean.starts_with('+') || clean.ends_with('+') {
            continue;
        }
        let next_tok = toks.get(idx + 1).map(|t| clean_amount_token(t));
        let next_unsupported = next_tok.is_some_and(is_unsupported_iso_code);
        let glued_unsupported = has_glued_unsupported_iso(clean);
        let trimmed_clean = if glued_unsupported {
            &clean[..clean.len() - 3]
        } else {
            clean
        };
        let parts_str: Vec<&str> = trimmed_clean.split('+').collect();
        if !(parts_str.len() == 2 || parts_str.len() == 3) {
            continue;
        }
        let iso = next_tok.and_then(detect_iso_currency);
        let has_sym = parts_str.iter().any(|p| token_has_currency_marker(p));
        let has_cur = has_sym || iso.is_some();
        if !has_cur && !allow_bare_numbers && !(next_unsupported || glued_unsupported) {
            continue;
        }
        let parsed: Vec<i64> = parts_str
            .iter()
            .filter_map(|p| parse_units(p).map(|u| u / 100))
            .collect();
        if parsed.len() == parts_str.len() && parsed.iter().all(|&v| v >= 0) {
            let has_unlisted_sym = parts_str.iter().any(|p| token_has_unlisted_currency_marker(p));
            if (has_sym || allow_bare_numbers)
                && (next_unsupported || glued_unsupported || has_unlisted_sym)
            {
                return AmountParse::Unsupported;
            }
            if !has_cur && !allow_bare_numbers {
                continue;
            }
            let Ok(sym) = detect_uniform_symbol_currency(&parts_str) else {
                return AmountParse::Unsupported;
            };
            let cur = resolve_buyin_currency(iso, sym, default_cur);
            let currency = if cur == Currency::Chips && default_cur == Currency::Chips && has_cur {
                Currency::Usd
            } else {
                cur
            };
            return additive_buyin(&parsed, currency);
        }
    }

    // 2. Check spaced additive runs: `A + B [+ C]`
    let mut i = 0usize;
    while i + 2 < toks.len() {
        if toks[i + 1] == "+" {
            let mut end = i + 2;
            let mut parts_str = vec![clean_amount_token(toks[i]), clean_amount_token(toks[i + 2])];
            while end + 2 < toks.len() && toks[end + 1] == "+" && parts_str.len() < 3 {
                parts_str.push(clean_amount_token(toks[end + 2]));
                end += 2;
            }
            let next_tok = toks.get(end + 1).map(|t| clean_amount_token(t));
            let next_unsupported = next_tok.is_some_and(is_unsupported_iso_code);
            let iso = next_tok.and_then(detect_iso_currency);
            let has_sym = parts_str.iter().any(|p| token_has_currency_marker(p));
            let has_cur = has_sym || iso.is_some();
            if has_cur || allow_bare_numbers || next_unsupported {
                let parsed: Vec<i64> = parts_str
                    .iter()
                    .filter_map(|p| parse_units(p).map(|u| u / 100))
                    .collect();
                if parsed.len() == parts_str.len() && parsed.iter().all(|&v| v >= 0) {
                    let has_unlisted_sym =
                        parts_str.iter().any(|p| token_has_unlisted_currency_marker(p));
                    if (has_sym || allow_bare_numbers) && (next_unsupported || has_unlisted_sym) {
                        return AmountParse::Unsupported;
                    }
                    if !has_cur && !allow_bare_numbers {
                        i += 1;
                        continue;
                    }
                    let Ok(sym) = detect_uniform_symbol_currency(&parts_str) else {
                        return AmountParse::Unsupported;
                    };
                    let cur = resolve_buyin_currency(iso, sym, default_cur);
                    return additive_buyin(&parsed, cur);
                }
            }
        }
        i += 1;
    }

    AmountParse::None
}

fn parse_single_amount(
    toks: &[&str],
    default_cur: Currency,
    allow_bare_numbers: bool,
) -> AmountParse {
    for (idx, &raw_tok) in toks.iter().enumerate() {
        if idx > 0 && toks[idx - 1].eq_ignore_ascii_case("to") {
            continue;
        }
        if idx > 0 && is_multiplier_token(toks[idx - 1]) {
            continue;
        }
        let clean = clean_amount_token(raw_tok);
        if clean.starts_with(['+', '#']) || !clean.bytes().any(|b| b.is_ascii_digit()) {
            continue;
        }
        let glued_unsupported = has_glued_unsupported_iso(clean);
        let numeric_clean = if glued_unsupported {
            &clean[..clean.len() - 3]
        } else {
            clean
        };
        if numeric_clean.ends_with('K')
            || numeric_clean.ends_with('k')
            || numeric_clean.ends_with('M')
            || numeric_clean.ends_with('m')
        {
            // Reject `$250K`, `$10M`, `$1.5M` guarantee tokens
            let prefix = &numeric_clean[..numeric_clean.len() - 1];
            if prefix.chars().any(|c| c.is_ascii_digit()) {
                continue;
            }
        }
        if let Some(&next) = toks.get(idx + 1) {
            if is_prize_qualifier_token(next) {
                continue;
            }
        }

        let sym_cur = detect_symbol_currency(numeric_clean);
        let has_unlisted_sym = token_has_unlisted_currency_marker(numeric_clean);
        let next_tok = toks.get(idx + 1).map(|t| clean_amount_token(t));
        let next_unsupported = next_tok.is_some_and(is_unsupported_iso_code);
        let next_iso = next_tok.and_then(detect_iso_currency);
        if (sym_cur.is_some() || has_unlisted_sym || allow_bare_numbers)
            && (next_unsupported || glued_unsupported || has_unlisted_sym)
        {
            if parse_units(numeric_clean).is_some_and(|u| u >= 0) {
                return AmountParse::Unsupported;
            }
        }
        if sym_cur.is_none() && next_iso.is_none() && !allow_bare_numbers {
            continue;
        }
        // Avoid catching raw title numbers (`12-M:`, `108` without currency unless `allow_bare_numbers`)
        if let Some(u) = parse_units(numeric_clean) {
            if u >= 0 {
                let Ok(cents) = i32::try_from(u / 100) else {
                    return AmountParse::Unsupported;
                };
                let cur = resolve_buyin_currency(next_iso, sym_cur, default_cur);
                if cents == 0 && sym_cur.is_none() && !allow_bare_numbers {
                    continue;
                }
                return AmountParse::Matched(ParsedBuyin {
                    buyin_cents: cents,
                    bounty_pool_cents: 0,
                    currency: cur,
                    known: true,
                });
            }
        }
    }
    AmountParse::None
}

/// True when `cash drop` appears in the (lower-case) title outside a `[Cash Drops]` / `[Cash Drop]` tag:
/// then it is the event's own free promo name, not a tag appended to a paid event.
fn has_cash_drop_outside_tag(lo: &str) -> bool {
    lo.replace("[cash drops]", "")
        .replace("[cash drop]", "")
        .contains("cash drop")
}

fn has_free_event_marker(lo: &str) -> bool {
    lo.contains("freeroll")
        || lo.contains("flipout")
        || has_cash_drop_outside_tag(lo)
        || has_word_ci(lo, "step 0")
        || lo.contains("step0")
}

fn is_amount_token_for_guarantee(t: &str, require_marker_or_km: bool) -> bool {
    let clean = clean_amount_token(t);
    if clean.is_empty()
        || clean.starts_with('+')
        || clean.starts_with('#')
        || !clean.chars().any(|c| c.is_ascii_digit())
    {
        return false;
    }
    let starts_ok = clean.starts_with(|c: char| c.is_ascii_digit())
        || detect_symbol_currency(clean).is_some();
    if !starts_ok {
        return false;
    }
    if !require_marker_or_km {
        return true;
    }
    let has_km = matches!(clean.as_bytes().last(), Some(b'k' | b'K' | b'm' | b'M'))
        && clean[..clean.len() - 1].chars().any(|c| c.is_ascii_digit());
    token_has_currency_marker(clean) || has_km
}

fn parse_guarantee_or_buyin_single_units(t: &str, require_marker_or_km: bool) -> Option<i64> {
    if !is_amount_token_for_guarantee(t, require_marker_or_km) {
        return None;
    }
    let clean = clean_amount_token(t);
    if clean.contains('+') && !clean.starts_with('+') && !clean.ends_with('+') {
        let mut sum = 0i64;
        for part in clean.split('+') {
            sum = sum.saturating_add(parse_units(part)?);
        }
        return Some(sum);
    }
    if let Some(&last) = clean.as_bytes().last() {
        if matches!(last, b'k' | b'K' | b'm' | b'M') {
            let mult: f64 = if matches!(last, b'k' | b'K') {
                1_000.0
            } else {
                1_000_000.0
            };
            let mut prefix = clean[..clean.len() - 1].trim();
            for pfx in ["US$", "CA$", "AU$", "NZ$", "R$", "C$"] {
                if prefix.len() > pfx.len()
                    && prefix
                        .get(..pfx.len())
                        .is_some_and(|s| s.eq_ignore_ascii_case(pfx))
                {
                    prefix = &prefix[pfx.len()..];
                    break;
                }
            }
            let prefix = prefix.trim_start_matches(pd_model::is_currency_symbol);
            let valid_num = !prefix.is_empty()
                && prefix.chars().any(|c| c.is_ascii_digit())
                && prefix
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == ',' || c == '.')
                && prefix.bytes().filter(|&b| b == b'.').count() <= 1;
            if valid_num {
                let stripped: String = prefix.chars().filter(|&c| c != ',').collect();
                if let Ok(v) = stripped.parse::<f64>() {
                    if v.is_finite() && v >= 0.0 {
                        return Some((v * mult * (UNIT_SCALE as f64)).round() as i64);
                    }
                }
            }
            return None;
        }
    }
    parse_units(clean)
}

fn is_currency_code_token(tok: &str) -> bool {
    let code = clean_amount_token(tok);
    matches!(code.len(), 3 | 4)
        && code.bytes().all(|b| b.is_ascii_alphabetic())
        && (detect_iso_currency(code).is_some() || is_unsupported_iso_code(code))
}

fn parse_amount_ending_at(toks: &[&str], keep: &[bool], end_idx: usize) -> Option<(usize, i64, bool)> {
    // The ISO suffix belongs to the amount on the left of a guarantee phrase,
    // just as it does on the right (`100,000 USD Guaranteed`).
    let has_iso = end_idx >= 2 && keep[end_idx - 1] && is_currency_code_token(toks[end_idx - 1]);
    let end_idx = end_idx - usize::from(has_iso);
    if end_idx >= 5
        && keep[end_idx - 5..end_idx].iter().all(|&k| k)
        && toks[end_idx - 4] == "+"
        && toks[end_idx - 2] == "+"
    {
        if let (Some(a), Some(b), Some(c)) = (
            parse_guarantee_or_buyin_single_units(toks[end_idx - 5], false),
            parse_guarantee_or_buyin_single_units(toks[end_idx - 3], false),
            parse_guarantee_or_buyin_single_units(toks[end_idx - 1], false),
        ) {
            return Some((end_idx - 5, a.saturating_add(b).saturating_add(c), true));
        }
    }
    if end_idx >= 3
        && keep[end_idx - 3..end_idx].iter().all(|&k| k)
        && toks[end_idx - 2] == "+"
    {
        if let (Some(a), Some(b)) = (
            parse_guarantee_or_buyin_single_units(toks[end_idx - 3], false),
            parse_guarantee_or_buyin_single_units(toks[end_idx - 1], false),
        ) {
            return Some((end_idx - 3, a.saturating_add(b), true));
        }
    }
    if end_idx >= 1 && keep[end_idx - 1] {
        let is_add = clean_amount_token(toks[end_idx - 1]).contains('+');
        if let Some(a) = parse_guarantee_or_buyin_single_units(toks[end_idx - 1], !has_iso) {
            return Some((end_idx - 1, a, is_add));
        }
    }
    None
}

fn parse_amount_starting_at(toks: &[&str], keep: &[bool], start_idx: usize) -> Option<(usize, i64)> {
    let prefix_iso = start_idx < toks.len() && keep[start_idx] && is_currency_code_token(toks[start_idx]);
    let start_idx = start_idx + usize::from(prefix_iso);
    if start_idx + 4 < toks.len()
        && keep[start_idx..start_idx + 5].iter().all(|&k| k)
        && toks[start_idx + 1] == "+"
        && toks[start_idx + 3] == "+"
    {
        if let (Some(a), Some(b), Some(c)) = (
            parse_guarantee_or_buyin_single_units(toks[start_idx], false),
            parse_guarantee_or_buyin_single_units(toks[start_idx + 2], false),
            parse_guarantee_or_buyin_single_units(toks[start_idx + 4], false),
        ) {
            return Some((start_idx + 5, a.saturating_add(b).saturating_add(c)));
        }
    }
    if start_idx + 2 < toks.len()
        && keep[start_idx..start_idx + 3].iter().all(|&k| k)
        && toks[start_idx + 1] == "+"
    {
        if let (Some(a), Some(b)) = (
            parse_guarantee_or_buyin_single_units(toks[start_idx], false),
            parse_guarantee_or_buyin_single_units(toks[start_idx + 2], false),
        ) {
            return Some((start_idx + 3, a.saturating_add(b)));
        }
    }
    if start_idx < toks.len() && keep[start_idx] {
        let has_next_iso = start_idx + 1 < toks.len()
            && keep[start_idx + 1]
            && is_currency_code_token(toks[start_idx + 1]);
        if let Some(a) = parse_guarantee_or_buyin_single_units(toks[start_idx], !prefix_iso && !has_next_iso) {
            let end_idx = if has_next_iso { start_idx + 2 } else { start_idx + 1 };
            return Some((end_idx, a));
        }
    }
    None
}

fn guarantee_phrase_len(toks: &[&str], keep: &[bool], i: usize) -> Option<usize> {
    if i >= toks.len() || !keep[i] {
        return None;
    }
    let norm = |idx: usize| {
        toks[idx]
            .trim_matches(|c: char| matches!(c, ',' | ')' | '(' | '[' | ']' | ':' | '.' | '!' | '-' | '–'))
    };
    let w0 = norm(i);
    let guaranteed = w0.eq_ignore_ascii_case("guaranteed");
    let prize = w0.eq_ignore_ascii_case("prize");
    if (guaranteed || prize) && i + 1 < toks.len() && keep[i + 1] {
        let w1 = norm(i + 1);
        if guaranteed && w1.eq_ignore_ascii_case("prize") && i + 2 < toks.len() && keep[i + 2] {
            let w2 = norm(i + 2);
            if w2.eq_ignore_ascii_case("pool") || w2.eq_ignore_ascii_case("money") {
                return Some(3);
            }
        }
        if (prize && (w1.eq_ignore_ascii_case("pool") || w1.eq_ignore_ascii_case("money")))
            || (guaranteed && w1.eq_ignore_ascii_case("prize"))
        {
            return Some(2);
        }
    }
    if guaranteed
        || w0.eq_ignore_ascii_case("guarantee")
        || w0.eq_ignore_ascii_case("gtd")
        || w0.eq_ignore_ascii_case("prizepool")
    {
        Some(1)
    } else {
        None
    }
}

/// Remove the guarantee/prize-pool amount around `Guarantee` / `Guaranteed` / `Gtd` /
/// `Prize Pool` / `Prize Money` / `Guaranteed Prize` regardless of word order: when amounts
/// appear on both sides, drop the larger amount (leaving the true buy-in); when on one side only,
/// drop that guarantee phrase and amount.
fn strip_guarantee_amounts<'a>(toks: &[&'a str]) -> Vec<&'a str> {
    let mut keep = vec![true; toks.len()];
    let mut i = 0usize;
    while i < toks.len() {
        if !keep[i] {
            i += 1;
            continue;
        }
        let Some(kw_len) = guarantee_phrase_len(toks, &keep, i) else {
            i += 1;
            continue;
        };
        let kw_end = i + kw_len;
        let after_conn = if kw_end < toks.len() && keep[kw_end] {
            let conn = toks[kw_end].trim_matches(|c: char| matches!(c, ',' | ':' | '.' | '-' | '–'));
            if conn.is_empty() || conn.eq_ignore_ascii_case("of") {
                kw_end + 1
            } else {
                kw_end
            }
        } else {
            kw_end
        };
        let left = parse_amount_ending_at(toks, &keep, i);
        let right = parse_amount_starting_at(toks, &keep, after_conn);
        match (left, right) {
            (Some((ls, lval, _)), Some((re, rval))) => {
                if lval >= rval {
                    for slot in &mut keep[ls..after_conn.min(toks.len())] {
                        *slot = false;
                    }
                    i = after_conn;
                    continue;
                } else {
                    for slot in &mut keep[i..re] {
                        *slot = false;
                    }
                    i = re;
                    continue;
                }
            }
            (Some((ls, _, is_add)), None) => {
                if !is_add {
                    for slot in &mut keep[ls..kw_end] {
                        *slot = false;
                    }
                }
            }
            (None, Some((re, _))) => {
                for slot in &mut keep[i..re] {
                    *slot = false;
                }
                i = re;
                continue;
            }
            (None, None) => {}
        }
        i = kw_end;
    }
    toks.iter()
        .enumerate()
        .filter_map(|(idx, &t)| keep[idx].then_some(t))
        .collect()
}

fn level_trimmed(s: &str) -> &str {
    let end = [" - Level", " - Table"]
        .iter()
        .filter_map(|pat| s.find(pat))
        .min()
        .unwrap_or(s.len());
    s[..end].trim()
}

fn is_satellite_title(lo: &str, title: &str, before_target: &str) -> bool {
    if has_satellite_marker(lo, title) {
        return true;
    }
    let rest = title[before_target.len()..].trim_start();
    let rest = rest.split_once(char::is_whitespace).map_or("", |(_, r)| r);
    rest.split_whitespace().next().map_or(true, |t| {
        t.chars().any(|c| c.is_ascii_digit()) || detect_symbol_currency(t).is_some()
    })
}

fn game_word_fallback_blocked(full: &str) -> bool {
    let lo = full.to_ascii_lowercase();
    if has_free_event_marker(&lo) || lo.contains("free roll") {
        return true;
    }
    let (before_target, has_target) = split_before_satellite_target(full);
    has_target && is_satellite_title(&lo, full, before_target)
}

/// Parse tournament buy-in, PKO bounty component, currency, and known flag from a header or title string.
pub fn parse_tournament_buyin(text: &str) -> ParsedBuyin {
    parse_tournament_buyin_with_context(text, Currency::Chips, false)
}

/// Same as [`parse_tournament_buyin`], with optional fallback XML/session currency and bare-number allowance
/// (used for iPoker XML `<buyin>10+1</buyin>` or Winamax `buyIn:` fragments).
pub fn parse_tournament_buyin_with_context(
    text: &str,
    default_cur: Currency,
    allow_bare_numbers: bool,
) -> ParsedBuyin {
    let norm = normalize_currency_mojibake(text);
    let norm = compact_price_spacing(norm.as_ref());
    let trimmed = trim_title_at_game_or_level(norm.as_ref());
    // With the ID removed, a title like " Omaha Series $55" may start
    // with a game marker. Let the guarded full-title fallback handle it.
    if trimmed.is_empty() && norm.trim().is_empty() {
        return ParsedBuyin::UNKNOWN;
    }

    let lo = trimmed.to_ascii_lowercase();
    let header_cur = resolve_buyin_currency(
        detect_iso_currency(trimmed),
        detect_symbol_currency(trimmed),
        default_cur,
    );

    // Explicit free / flipout tournaments (`known = true, buyin_cents = 0`)
    // Charity tournaments without explicit currency stay UNKNOWN (SharkScope proves e.g. $5/$12 paid buy-ins)
    if has_free_event_marker(&lo) {
        return ParsedBuyin {
            buyin_cents: 0,
            bounty_pool_cents: 0,
            currency: if header_cur == Currency::Chips {
                Currency::Usd
            } else {
                header_cur
            },
            known: true,
        };
    }

    // For satellites (`... to ...` / `... к ...`), ONLY parse the buy-in BEFORE `" to "` / `" к "`
    // so target tournament prices (`MEGA to $525 Bounty Hunters`) never leak into the satellite's buy-in.
    let (mut candidate_slice, mut is_satellite_target) = split_before_satellite_target(trimmed);
    if is_satellite_target && !is_satellite_title(&lo, trimmed, candidate_slice) {
        // Plain event title containing ` to ` (`Road to Millions $10+$1`).
        candidate_slice = trimmed;
        is_satellite_target = false;
    }
    let raw_toks: Vec<&str> = candidate_slice.split_whitespace().collect();
    let toks = strip_guarantee_amounts(&raw_toks);

    match parse_additive_sequence(&toks, header_cur, allow_bare_numbers) {
        AmountParse::Matched(mut res) => {
            if res.currency == Currency::Chips && default_cur != Currency::Chips {
                res.currency = default_cur;
            }
            return res;
        }
        AmountParse::Unsupported => return ParsedBuyin::UNKNOWN,
        AmountParse::None => {}
    }
    match parse_single_amount(&toks, header_cur, allow_bare_numbers) {
        AmountParse::Matched(mut res) => {
            if res.currency == Currency::Chips && default_cur != Currency::Chips {
                res.currency = default_cur;
            }
            return res;
        }
        AmountParse::Unsupported => return ParsedBuyin::UNKNOWN,
        AmountParse::None => {}
    }

    // Non-satellites already tried the entire trimmed title, including zero buy-ins.
    if !is_satellite_target {
        // Fallback past game words (`WSOP Omaha Series $55`) when level/table suffixes are stripped,
        // while stripping parenthesized non-additive stakes like `Hold'em No Limit ($1 / $2)` / `($2)`.
        let full = level_trimmed(norm.as_ref());
        let clean_full = {
            let t = full.trim_end();
            if t.ends_with(')') {
                if let Some((before, inside)) = t.rsplit_once('(') {
                    if !inside.contains('+') {
                        before.trim_end()
                    } else {
                        t
                    }
                } else {
                    t
                }
            } else {
                t
            }
        };
        if clean_full.len() > trimmed.len() && !game_word_fallback_blocked(clean_full) {
            let full_raw: Vec<&str> = clean_full.split_whitespace().collect();
            let full_toks = strip_guarantee_amounts(&full_raw);
            let cur = resolve_buyin_currency(
                detect_iso_currency(clean_full),
                detect_symbol_currency(clean_full),
                default_cur,
            );
            match parse_additive_sequence(&full_toks, cur, false) {
                AmountParse::Matched(res) => return res,
                AmountParse::Unsupported => return ParsedBuyin::UNKNOWN,
                AmountParse::None => {}
            }
            match parse_single_amount(&full_toks, cur, false) {
                AmountParse::Matched(res) => return res,
                AmountParse::Unsupported => return ParsedBuyin::UNKNOWN,
                AmountParse::None => {}
            }
        }
    }

    // `[Cash Drops]` tag without an explicit buy-in: free event.
    if lo.contains("cash drop") {
        return ParsedBuyin {
            buyin_cents: 0,
            bounty_pool_cents: 0,
            currency: if header_cur == Currency::Chips {
                Currency::Usd
            } else {
                header_cur
            },
            known: true,
        };
    }

    ParsedBuyin::UNKNOWN
}

#[inline]
fn contains_mystery_token(lo: &str) -> bool {
    lo.contains("mystery") || lo.contains("myster¥") || lo.contains("myster￥")
}

/// Canonical SharkScope-verified tournament format classifier across all 12 rooms.
/// Precedence prevents satellites to PKO events, `Bounty BLASTOFF`, `Mystery Battle Royale`,
/// `Showdown [Mystery Bounty]`, `Heater`, `Friday Night Fight`, etc. from being misbucketed.
pub fn detect_tournament_format_canonical(
    room: Room,
    title: &str,
    id_prefix: &str,
    has_seat_bounty: bool,
    bounty_pool_cents: i32,
) -> GameFormat {
    let lo = title.to_ascii_lowercase();

    // 1. Flip & Go / Flipout / Cash Drop promos
    if lo.contains("flipout")
        || lo.contains("flip & go")
        || lo.contains("flip&go")
        || (lo.contains("cash drop") && has_cash_drop_outside_tag(&lo))
        || (lo.contains("cash drop") && {
            let pb = parse_tournament_buyin(title);
            !(pb.known && pb.buyin_cents > 0)
        })
    {
        return GameFormat::Flipout;
    }

    // 2. Battle Royale (#BR prefix or explicit Battle Royale) — GGPoker 18-max format only!
    if (id_prefix == "BR" && matches!(room, Room::GGPoker | Room::Unknown))
        || (room == Room::GGPoker && lo.contains("battle royale"))
    {
        return GameFormat::BattleRoyale;
    }

    // 3. Satellites / Step / MEGA to ... / N Seats to ... (must run BEFORE PKO/Mystery)
    if has_satellite_marker(&lo, title) {
        return GameFormat::Satellite;
    }

    // 4. Spin & Gold / BLAST / Expresso / Twister / Windfall / Jackpot / Party SPINS
    // (NOTE: `Bounty BLASTOFF` is PKO, NOT BlastSpin!)
    let is_blastoff = lo.contains("blast-off") || lo.contains("blastoff");
    if id_prefix == "SG"
        || lo.contains("spin&gold")
        || lo.contains("spin & gold")
        || lo.contains("spin & go")
        || lo.contains("spin&go")
        || lo.contains("spin and go")
        || lo.contains("cosmic spin")
        || lo.contains("expresso")
        || lo.contains("twister")
        || lo.contains("jackpot sng")
        || lo.contains("sng jackpot")
        || lo.contains("jackpot poker")
        || lo.contains("blitz jackpot")
        || lo.contains("partypoker spins")
        || lo.contains("spins ultra")
        || lo.contains("spins over")
        || has_word_ci(&lo, "windfall")
        || (has_word_ci(&lo, "spins")
            && !lo.contains("bounty")
            && !contains_mystery_token(&lo)
            && !has_ko_word(&lo))
        || (!is_blastoff && has_word_ci(&lo, "blast"))
    {
        return GameFormat::BlastSpin;
    }

    // 4b. WPT Global Rocket Dash (10BB hyper format — separate from regular MTT/PKO so
    // `game_formats: ["mtt", "pko"]` never pulls 10BB short-stack hyper hands).
    if lo.contains("rocket dash") {
        return GameFormat::RocketDash;
    }

    let is_explicit_nlh_code = lo.contains("-nlh:")
        || (has_word_ci(&lo, "nlh") && !lo.contains("bounty") && !contains_mystery_token(&lo));

    // 5. Mystery Bounty (including GG brands stripped by H2N3 converters, SharkScope rules, WPT `MYSTER¥`, and iPoker Mysterium)
    let is_showdown_pko_exception = lo.contains("thursday snowdown")
        || lo.contains("mini sunday showdown")
        || (lo.contains("saturday showdown") && !lo.contains("mini saturday showdown"));
    if id_prefix == "MB"
        || contains_mystery_token(&lo)
        || lo.contains("mysterium")
        || title.contains("Мистери")
        || title.contains("мистери")
        || lo.contains("wonderbox")
        || lo.contains("golden vault")
        || lo.contains("secret ko")
        || (matches!(room, Room::PokerStars | Room::Unknown)
            && (has_word_ci(&lo, "enigma") || has_word_ci(&lo, "cryptic")))
        || ((lo.contains("showdown") || lo.contains("snowdown"))
            && !is_explicit_nlh_code
            && !is_showdown_pko_exception)
    {
        return GameFormat::MysteryBounty;
    }

    // Native PokerStars (.com/.es) omits tournament titles from raw HH headers, writing only a
    // 3-part buy-in (prize+bounty+rake). Verified on 3,815 real files: PKO/KO ALWAYS lists each
    // player's bounty on Seat lines (2,751/2,751), while Mystery Bounty NEVER does (0/1,064).
    let has_explicit_pko_title = lo.contains("bounty")
        || lo.contains("bounties")
        || lo.contains("knockout")
        || lo.contains("knock-out")
        || lo.contains("progressive")
        || lo.contains("pko")
        || has_ko_word(&lo);
    if room == Room::PokerStars
        && bounty_pool_cents > 0
        && !has_seat_bounty
        && !has_explicit_pko_title
    {
        return GameFormat::MysteryBounty;
    }

    // 6. PKO / Knockout / Bounty + proven GG PKO brands + iPoker Eliminator
    if has_seat_bounty
        || bounty_pool_cents > 0
        || lo.contains("bounty")
        || lo.contains("bounties")
        || lo.contains("eliminator")
        || title.contains("Баунти")
        || title.contains("баунти")
        || lo.contains("knockout")
        || lo.contains("knock-out")
        || lo.contains("pko")
        || has_ko_word(&lo)
        || lo.contains("kill the")
        || lo.contains("space ko")
        || is_showdown_pko_exception
        || lo.contains("heater")
        || lo.contains("friday night fight")
        || lo.contains("thursday throwdown")
        || lo.contains("friday fisticuffs")
        || lo.contains("tuesday takedown")
        || lo.contains("sunday kickstarter")
        || lo.contains("spring showers")
        || lo.contains("mini showers")
        || lo.contains("power hour")
        || lo.contains("monday hangover")
        || lo.contains("fast furious friday")
        || (lo.contains("super six") && !is_explicit_nlh_code)
    {
        return GameFormat::Pko;
    }

    // 7. SNG
    if lo.contains("sit & go") || lo.contains("sit&go") || has_word_ci(&lo, "sng") {
        return GameFormat::Sng;
    }

    GameFormat::Mtt
}

/// Detect PokerStars Spin & Go from header/table/starting-chip invariants (`3-max`, table `<tid> 1`,
/// total starting chip pool across seated players in `{900, 1200, 1500} * UNIT_SCALE`).
#[inline]
pub fn is_pokerstars_spin_and_go(
    room: Room,
    title_or_header: &str,
    table_name: &str,
    table_max: u8,
    tournament_id: Option<&str>,
    total_start_chips: i128,
) -> bool {
    if !matches!(room, Room::PokerStars | Room::AutopilotPoker) || table_max != 3 {
        return false;
    }
    let Some(tid) = tournament_id.map(str::trim).filter(|t| !t.is_empty()) else {
        return false;
    };
    if table_name.trim() != format!("{tid} 1") {
        return false;
    }
    let lo = title_or_header.to_ascii_lowercase();
    if lo.contains("satellite")
        || lo.contains("bounty")
        || lo.contains("knockout")
        || lo.contains("knock-out")
        || lo.contains("pko")
        || lo.contains("mystery")
        || has_ko_word(&lo)
    {
        return false;
    }
    let u = pd_model::UNIT_SCALE as i128;
    total_start_chips == 900 * u || total_start_chips == 1200 * u || total_start_chips == 1500 * u
}

/// Extract the clean tournament ID (e.g. PokerStars/GG `"746658986548"`, CoinPoker `"998877"`,
/// Winamax `"512034707"`, iPoker `<tournamentcode>`) from raw hand history text.
pub fn extract_tournament_id_from_raw(room: Room, raw_text: &str) -> Option<String> {
    fn take_tid_token(s: &str) -> Option<String> {
        let tok: String = s
            .trim()
            .trim_start_matches('#')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if !tok.is_empty() && tok.len() <= 40 && tok.chars().any(|c| c.is_ascii_digit()) {
            Some(tok)
        } else {
            None
        }
    }

    let trimmed = raw_text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('<') {
        if let Some(s) = trimmed.find("<tournamentcode>") {
            let after = &trimmed[s + "<tournamentcode>".len()..];
            if let Some(e) = after.find("</tournamentcode>") {
                let val = after[..e].trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
        return None;
    }

    // Winamax never prints `Tournament #`: the ID sits in the table title and inside the HandId.
    if let Some(header) = trimmed.lines().next().filter(|l| l.starts_with("Winamax Poker")) {
        if !header.contains("Tournament") {
            return None;
        }
        let hand_id = extract_winamax_hand_id(header).unwrap_or_default();
        return winamax_tournament_id(extract_table_name(trimmed).unwrap_or_default(), &hand_id);
    }

    for line in trimmed.lines().map(str::trim).filter(|l| !l.is_empty()).take(5) {
        if room == Room::CoinPoker {
            if let Some(rest) = line.strip_prefix("Tournament '") {
                if let Some(mid) = rest.find("' '") {
                    let after = &rest[mid + "' '".len()..];
                    if let Some(end) = after.find('\'') {
                        if let Some(tid) = take_tid_token(&after[..end]) {
                            return Some(tid);
                        }
                    }
                }
            }
        }
        let lo = line.to_ascii_lowercase();
        if let Some(pos) = lo.find("tournament #") {
            if let Some(tid) = take_tid_token(&line[pos + "tournament #".len()..]) {
                return Some(tid);
            }
        }
        if let Some(pos) = lo.find("(tournament:") {
            let after = &line[pos + "(tournament:".len()..];
            let inner = after.split(')').next().unwrap_or(after);
            if let Some(tid) = take_tid_token(inner) {
                return Some(tid);
            }
        }
    }
    None
}

fn strip_redundant_iso_suffix(s: &str) -> Cow<'_, str> {
    let t = s.trim();
    if t.is_empty() {
        return Cow::Borrowed("");
    }
    let lo = t.to_ascii_lowercase();
    for iso in [
        " usdt", " cpcc", " usd", " eur", " gbp", " cny", " rmb", " jpy", " cad", " brl", " rub",
    ] {
        if lo.ends_with(iso) {
            let prefix = t[..t.len() - iso.len()].trim_end();
            if detect_symbol_currency(prefix).is_some() {
                return Cow::Owned(prefix.to_string());
            }
        }
    }
    Cow::Borrowed(t)
}

fn is_zero_additive_buyin(expr: &str) -> bool {
    let stripped = strip_redundant_iso_suffix(expr);
    let clean = stripped.trim();
    if !clean.contains('+') {
        return false;
    }
    let parts: Vec<&str> = clean.split('+').map(str::trim).collect();
    !parts.is_empty() && parts.iter().all(|p| parse_units(p) == Some(0))
}

/// Extract clean additive tournament buy-in breakdown (e.g. `"$9.72+$9.72+$2.16"`, `"18€+2€"`)
/// from raw hand text without trailing redundant ISO currency when a symbol is present.
pub fn extract_tournament_buyin_raw_from_raw(room: Room, raw_text: &str) -> Option<String> {
    let trimmed = raw_text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('<') {
        if let Some(s) = trimmed.find("<buyin>") {
            let after = &trimmed[s + "<buyin>".len()..];
            if let Some(e) = after.find("</buyin>") {
                let norm = normalize_currency_mojibake(after[..e].trim());
                let val = strip_redundant_iso_suffix(norm.as_ref()).trim().to_string();
                if !val.is_empty() && !is_zero_additive_buyin(&val) && val != "$0" && val != "0" {
                    return Some(val);
                }
            }
        }
        return None;
    }

    for line in trimmed.lines().map(str::trim).filter(|l| !l.is_empty()).take(5) {
        let norm = normalize_currency_mojibake(line);
        let l = norm.as_ref();
        let l_lo = l.to_ascii_lowercase();

        // Winamax / explicit `buyIn: 18€ + 2€`
        if room == Room::Winamax || l_lo.contains("buyin:") {
            if let Some(bpos) = l_lo.find("buyin:") {
                let after = l[bpos + "buyin:".len()..].trim_start();
                let mut end = after.len();
                let after_lo = after.to_ascii_lowercase();
                for stop in [" level:", " - ", " hold'em", " holdem", " omaha"] {
                    if let Some(p) = after_lo.find(stop) {
                        if p < end {
                            end = p;
                        }
                    }
                }
                let raw_expr = after[..end].trim();
                let compact = if raw_expr.contains('+') {
                    raw_expr
                        .split('+')
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join("+")
                } else {
                    raw_expr.to_string()
                };
                let cleaned = strip_redundant_iso_suffix(&compact).trim().to_string();
                if !cleaned.is_empty()
                    && !is_zero_additive_buyin(&cleaned)
                    && parse_tournament_buyin(&cleaned).known
                {
                    return Some(cleaned);
                }
            }
        }

        let compact = compact_price_spacing(l);
        let scope = trim_title_at_game_or_level(&compact);
        let (candidate, _) = split_before_satellite_target(scope);
        let raw_toks: Vec<&str> = candidate.split_whitespace().collect();
        // Keep spaced currency prefixes attached to their numeric term (`kr 237.50+kr 237.50+kr 25.00`,
        // `CHF 237.50+CHF 237.50+CHF 25.00`) so splitting on whitespace never severs the prefix.
        let mut toks: Vec<Cow<'_, str>> = Vec::with_capacity(raw_toks.len());
        let mut ri = 0usize;
        while ri < raw_toks.len() {
            let mut cur = Cow::Borrowed(raw_toks[ri]);
            while ri + 1 < raw_toks.len() {
                let cur_clean = clean_amount_token(&cur);
                let tail = cur_clean.rsplit('+').next().unwrap_or(cur_clean);
                let next_clean = clean_amount_token(raw_toks[ri + 1]);
                if pd_model::is_standalone_currency_prefix(tail)
                    && next_clean
                        .as_bytes()
                        .first()
                        .is_some_and(|b| b.is_ascii_digit())
                {
                    cur = Cow::Owned(format!("{cur} {}", raw_toks[ri + 1]));
                    ri += 1;
                } else {
                    break;
                }
            }
            toks.push(cur);
            ri += 1;
        }

        // 1. Glued additive (`$9.72+$9.72+$2.16`, `9€+9€+2€`, `kr 237.50+kr 237.50+kr 25.00`)
        for (idx, raw_tok) in toks.iter().enumerate() {
            let clean = clean_amount_token(raw_tok.as_ref());
            if !clean.contains('+') || clean.starts_with('+') || clean.ends_with('+') {
                continue;
            }
            let parts: Vec<&str> = clean.split('+').collect();
            if !(parts.len() == 2 || parts.len() == 3) {
                continue;
            }
            if parts.iter().any(|p| parse_units(p).is_none()) {
                continue;
            }
            let next_iso = toks
                .get(idx + 1)
                .map(|t| clean_amount_token(t.as_ref()))
                .filter(|t| detect_iso_currency(t).is_some() || is_unsupported_iso_code(t));
            let has_cur = parts.iter().any(|p| token_has_currency_marker(p)) || next_iso.is_some();
            if !has_cur {
                continue;
            }
            let has_sym = parts
                .iter()
                .any(|p| detect_symbol_currency(p).is_some() || token_has_unlisted_currency_marker(p));
            let expr = if let Some(iso) = next_iso.filter(|i| is_unsupported_iso_code(i)) {
                format!("{clean} {iso}")
            } else if has_sym {
                clean.to_string()
            } else if let Some(iso) = next_iso {
                format!("{clean} {iso}")
            } else {
                clean.to_string()
            };
            if !is_zero_additive_buyin(&expr) {
                return Some(expr);
            }
        }

        // 2. Spaced additive (`18€ + 2€`, `$9.72 + $9.72 + $2.16`)
        let mut i = 0usize;
        while i + 2 < toks.len() {
            if toks[i + 1].as_ref() == "+" {
                let mut end = i + 2;
                let mut parts = vec![
                    clean_amount_token(toks[i].as_ref()),
                    clean_amount_token(toks[i + 2].as_ref()),
                ];
                while end + 2 < toks.len() && toks[end + 1].as_ref() == "+" && parts.len() < 3 {
                    parts.push(clean_amount_token(toks[end + 2].as_ref()));
                    end += 2;
                }
                if parts.iter().all(|p| parse_units(p).is_some()) {
                    let next_iso = toks
                        .get(end + 1)
                        .map(|t| clean_amount_token(t.as_ref()))
                        .filter(|t| detect_iso_currency(t).is_some() || is_unsupported_iso_code(t));
                    let has_cur =
                        parts.iter().any(|p| token_has_currency_marker(p)) || next_iso.is_some();
                    if has_cur {
                        let has_sym = parts.iter().any(|p| {
                            detect_symbol_currency(p).is_some()
                                || token_has_unlisted_currency_marker(p)
                        });
                        let joined = parts.join("+");
                        let expr =
                            if let Some(iso) = next_iso.filter(|i| is_unsupported_iso_code(i)) {
                                format!("{joined} {iso}")
                            } else if has_sym {
                                joined
                            } else if let Some(iso) = next_iso {
                                format!("{joined} {iso}")
                            } else {
                                joined
                            };
                        if !is_zero_additive_buyin(&expr) {
                            return Some(expr);
                        }
                    }
                }
            }
            i += 1;
        }
    }
    None
}

/// Remove degenerate tournament titles that are merely a duplicate of the buy-in breakdown,
/// `$0+$0`, or literal `"Tournament #<id>"`.
pub fn clean_tournament_display_title(
    raw_title: Option<&str>,
    tournament_id: Option<&str>,
    buyin_raw: Option<&str>,
) -> Option<String> {
    let norm_owned = normalize_currency_mojibake(raw_title?.trim());
    let t = norm_owned.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(tid) = tournament_id.map(str::trim).filter(|s| !s.is_empty()) {
        let tid_clean = tid.trim_start_matches('#');
        if t.eq_ignore_ascii_case(&format!("Tournament #{tid_clean}"))
            || t.eq_ignore_ascii_case(&format!("#{tid_clean}"))
        {
            return None;
        }
    }
    let t_no_iso = strip_redundant_iso_suffix(t);
    if is_zero_additive_buyin(t_no_iso.as_ref()) {
        return None;
    }
    if let Some(bi) = buyin_raw.map(str::trim).filter(|s| !s.is_empty()) {
        let bi_no_iso = strip_redundant_iso_suffix(bi);
        let norm_cmp = |s: &str| {
            s.chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_ascii_lowercase()
        };
        if norm_cmp(t_no_iso.as_ref()) == norm_cmp(bi_no_iso.as_ref()) {
            return None;
        }
    }
    Some(t.to_string())
}

/// Extract the clean tournament title from raw hand text for per-tournament display.
pub fn extract_tournament_title_from_raw(room: Room, raw_text: &str) -> Option<String> {
    let trimmed = raw_text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('<') {
        // iPoker XML: <tournamentname>...</tournamentname>
        if let Some(s) = trimmed.find("<tournamentname>") {
            let after = &trimmed[s + "<tournamentname>".len()..];
            if let Some(e) = after.find("</tournamentname>") {
                let val = normalize_currency_mojibake(after[..e].trim()).into_owned();
                if !val.is_empty() {
                    return Some(val);
                }
            }
        }
        return None;
    }

    let first_line = trimmed.lines().find(|l| !l.trim().is_empty())?.trim();
    match room {
        Room::Winamax => {
            // `Winamax Poker - Tournament "AFTER WORK" buyIn: ...`
            if let Some(q1) = first_line.find('"') {
                if let Some(q2) = first_line[q1 + 1..].find('"') {
                    let t = first_line[q1 + 1..q1 + 1 + q2].trim();
                    if !t.is_empty() {
                        return Some(normalize_currency_mojibake(t).into_owned());
                    }
                }
            }
            Some(trim_title_at_game_or_level(first_line).to_string())
        }
        Room::Poker888 => {
            for line in trimmed.lines().take(5) {
                let l = line.trim();
                if let Some(rest) = l.strip_prefix("Tournament #") {
                    let (_, title) = split_tournament_header(rest);
                    let clean = title.split(" - Table").next().unwrap_or("").trim();
                    if !clean.is_empty() {
                        return Some(normalize_currency_mojibake(clean).into_owned());
                    }
                }
            }
            None
        }
        Room::CoinPoker => {
            // Native CoinPoker often stores the tournament name on line 2 (`Tournament '<name>' '<tid>' ...`)
            if let Some(line2) = trimmed.lines().nth(1).map(str::trim) {
                if let Some(rest) = line2.strip_prefix("Tournament '") {
                    if let Some(end1) = rest.find("' '") {
                        let name = rest[..end1].trim();
                        if !name.is_empty() {
                            return Some(normalize_currency_mojibake(name).into_owned());
                        }
                    }
                }
            }
            if let Some(tpos) = first_line.find("Tournament #") {
                let after = &first_line[tpos + "Tournament #".len()..];
                let clean = trim_title_at_game_or_level(split_tournament_header(after).1);
                if !clean.is_empty() {
                    return Some(normalize_currency_mojibake(clean).into_owned());
                }
            }
            None
        }
        Room::Wpn if first_line.starts_with("Game Hand #") || first_line.starts_with("Hand #") => {
            if let Some(tpos) = first_line.find("Tournament #") {
                let after = &first_line[tpos..];
                let clean = after.split(" - Level").next().unwrap_or(after).trim();
                return Some(clean.to_string());
            }
            None
        }
        Room::IPoker => {
            for line in trimmed.lines().take(5) {
                let l = line.trim();
                if let Some(rest) = l.strip_prefix("Table ") {
                    let name = rest.split("(Tournament:").next().unwrap_or(rest).trim();
                    if !name.is_empty() {
                        return Some(normalize_currency_mojibake(name).into_owned());
                    }
                }
            }
            if let Some(tpos) = first_line.find("Tournament #") {
                let after = &first_line[tpos + "Tournament #".len()..];
                let clean = trim_title_at_game_or_level(split_tournament_header(after).1);
                if !clean.is_empty() {
                    return Some(normalize_currency_mojibake(clean).into_owned());
                }
            }
            None
        }
        Room::GGPoker => {
            if let Some(tpos) = first_line.find("Tournament #") {
                let after = &first_line[tpos + "Tournament #".len()..];
                let clean = trim_title_at_game_or_level(split_tournament_header(after).1);
                if !clean.is_empty() {
                    return Some(normalize_currency_mojibake(clean).into_owned());
                }
            }
            if let Some(hpos) = first_line.find("Hand #") {
                if let Some((_, rhs)) = first_line[hpos..].split_once(':') {
                    let clean = trim_title_at_game_or_level(rhs.trim())
                        .split(" - 20")
                        .next()
                        .unwrap_or("")
                        .trim();
                    if !clean.is_empty() {
                        return Some(normalize_currency_mojibake(clean).into_owned());
                    }
                }
            }
            None
        }
        _ => {
            if let Some(tpos) = first_line.find("Tournament #") {
                let after = &first_line[tpos + "Tournament #".len()..];
                let clean = trim_title_at_game_or_level(split_tournament_header(after).1);
                if !clean.is_empty() {
                    return Some(normalize_currency_mojibake(clean).into_owned());
                }
            }
            None
        }
    }
}

/// Fast lines-1..15 header reclassifier used by [`Database::backfill_hand_headers`] to update
/// legacy `.pddb` `HandRec` (`format`, `buyin_cents`, `bounty_pool_cents`, `buyin_currency`, `flags`)
/// in place from `raw_blocks.zst` without full event re-parsing or re-import.
/// Returns `Some((format, buyin_cents, bounty_pool_cents, buyin_currency, flags))` ONLY when anything changed.
pub fn reclassify_raw_header(
    room: Room,
    raw_text: &str,
    existing: &HandRec,
) -> Option<(u8, i32, i32, u8, u32)> {
    reclassify_raw_header_with_source(room, None, raw_text, existing)
}

/// Check parenthesized seat segments after `: ` so nicknames with `bounty` (e.g. `bounty_king`
/// or `Player (bounty)`) never trigger PKO, while `(5000 in chips, $4.60 bounty) (moved ...)` does.
pub fn seat_line_has_bounty(line: &str) -> bool {
    if !line.starts_with("Seat ") {
        return false;
    }
    let Some((_, after_colon)) = line.split_once(": ") else {
        return false;
    };
    let mut rest = after_colon;
    while let Some(open) = rest.find('(') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find(')') else {
            break;
        };
        let inner = &after_open[..close];
        let inner_lo = inner.trim_start().to_ascii_lowercase();
        let starts_amount = inner.trim_start().starts_with(|c: char| {
            c.is_ascii_digit() || pd_model::is_currency_symbol(c)
        }) || pd_model::strip_leading_currency(inner.trim_start()).is_some();
        if (inner_lo.contains("bounty") || inner_lo.contains("recompensa"))
            && (inner_lo.contains("in chips") || inner_lo.contains("en fichas") || starts_amount)
        {
            return true;
        }
        rest = &after_open[close + 1..];
    }
    false
}

/// Same as [`reclassify_raw_header`], with optional original `source_path` (from `uploads`) so
/// H2N3-converted PokerStars headers keep/upgrade file-level [`crate::SourceFormatHint`] tags identically to import.
pub fn reclassify_raw_header_with_source(
    room: Room,
    source_path: Option<&str>,
    raw_text: &str,
    existing: &HandRec,
) -> Option<(u8, i32, i32, u8, u32)> {
    let trimmed = raw_text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.is_empty() {
        return None;
    }

    let hint = source_path
        .map(crate::detect_source_format_hint)
        .unwrap_or(crate::SourceFormatHint::None);

    let existing_has_seat_bounty_or_pko = (existing.flags & hand_flags::HAS_PKO) != 0;
    let has_seat_bounty = trimmed
        .lines()
        .take(18)
        .any(seat_line_has_bounty);
    let has_bounty_elim =
        !has_seat_bounty && pd_model::raw_text_has_bounty_elim_award(trimmed);

    let (mut new_fmt, mut pb): (GameFormat, ParsedBuyin) = if room == Room::IPoker && trimmed.starts_with('<')
    {
        let mut header_end = trimmed.len().min(2048);
        while header_end > 0 && !trimmed.is_char_boundary(header_end) {
            header_end -= 1;
        }
        let header_slice = &trimmed[..header_end];
        let extract_tag = |tag: &str| -> String {
            let open = format!("<{tag}>");
            let close = format!("</{tag}>");
            if let Some(s) = header_slice.find(&open) {
                let after = &header_slice[s + open.len()..];
                if let Some(e) = after.find(&close) {
                    return after[..e].trim().to_string();
                }
            }
            String::new()
        };
        let tcode = extract_tag("tournamentcode");
        if tcode.is_empty() || tcode == "0" {
            return None;
        }
        let tcur_explicit = currency_from_code(&extract_tag("tournamentcurrency"));
        let xml_cur = currency_from_code(&extract_tag("currency"));
        let tcur = if tcur_explicit != Currency::Chips {
            tcur_explicit
        } else {
            xml_cur
        };
        let buyin_s = extract_tag("buyin");
        let tname = extract_tag("tournamentname");
        let pb = parse_tournament_buyin_with_context(&buyin_s, tcur, !buyin_s.is_empty());
        let fmt = detect_tournament_format_canonical(
            Room::IPoker,
            &tname,
            "",
            has_seat_bounty,
            pb.bounty_pool_cents,
        );
        (fmt, pb)
    } else {
        let mut lines_iter = trimmed.lines().map(str::trim).filter(|l| !l.is_empty());
        let line0 = lines_iter.next()?;
        let line1 = lines_iter.next().unwrap_or("");
        let line2 = lines_iter.next().unwrap_or("");

        match room {
            Room::GGPoker => {
                let id_prefix: String = line0
                    .find("Hand #")
                    .or_else(|| line0.find("Game #"))
                    .map(|p| {
                        line0[p + "Hand #".len()..]
                            .chars()
                            .take_while(|c| c.is_ascii_alphabetic())
                            .collect()
                    })
                    .unwrap_or_default();
                let is_tourn_prefix = matches!(id_prefix.as_str(), "TM" | "SG" | "BR" | "MB");
                let has_tourn_kw = line0.contains("Tournament #");
                if !is_tourn_prefix && !has_tourn_kw {
                    if !GameFormat::from_u8(existing.format).is_tournament() {
                        return None;
                    }
                    return None;
                }
                let after_t = if let Some(tpos) = line0.find("Tournament #") {
                    split_tournament_header(&line0[tpos + "Tournament #".len()..]).1
                } else {
                    line0
                };
                let pb = parse_tournament_buyin(after_t);
                let fmt = match id_prefix.as_str() {
                    "RC" => GameFormat::SnapZoom,
                    "SG" => GameFormat::BlastSpin,
                    "BR" => GameFormat::BattleRoyale,
                    "MB" => GameFormat::MysteryBounty,
                    "HD" | "OM" | "SD" => GameFormat::Cash,
                    _ => detect_tournament_format_canonical(
                        Room::GGPoker,
                        after_t,
                        &id_prefix,
                        has_seat_bounty,
                        pb.bounty_pool_cents,
                    ),
                };
                (fmt, pb)
            }
            Room::Poker888 => {
                let tour_line = trimmed
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .take(6)
                    .find(|l| l.starts_with("Tournament #"))?;
                let rest = &tour_line["Tournament #".len()..];
                let pb = parse_tournament_buyin(split_tournament_header(rest).1);
                let mut fmt = detect_tournament_format_canonical(
                    Room::Poker888,
                    tour_line,
                    "",
                    has_seat_bounty,
                    pb.bounty_pool_cents,
                );
                // Preserve existing BlastSpin classification detected from 3-max chip stacks on datamined #123456789
                if fmt == GameFormat::Mtt && GameFormat::from_u8(existing.format) == GameFormat::BlastSpin {
                    fmt = GameFormat::BlastSpin;
                }
                (fmt, pb)
            }
            Room::CoinPoker => {
                let (title, pb) = if let Some(tpos) = line0.find("Tournament #") {
                    let (_, after_t) = split_tournament_header(&line0[tpos + "Tournament #".len()..]);
                    (after_t, parse_tournament_buyin(after_t))
                } else if let Some(rest) = line1.strip_prefix("Tournament '") {
                    let tname = rest.split("' '").next().unwrap_or(rest);
                    (tname, parse_tournament_buyin(tname))
                } else {
                    return None;
                };
                let fmt = detect_tournament_format_canonical(
                    Room::CoinPoker,
                    title,
                    "",
                    has_seat_bounty,
                    pb.bounty_pool_cents,
                );
                (fmt, pb)
            }
            Room::Winamax => {
                let l0_lo = line0.to_ascii_lowercase();
                if !GameFormat::from_u8(existing.format).is_tournament()
                    && !l0_lo.contains("tournament")
                    && !l0_lo.contains("expresso")
                    && !l0_lo.contains("buyin:")
                {
                    return None;
                }
                if l0_lo.contains("go fast") || l0_lo.contains("hold-up") || l0_lo.contains("holdup") {
                    return None;
                }
                let pb = if let Some(bpos) = l0_lo.find("buyin:") {
                    let after = &line0[bpos + 6..];
                    let end = after
                        .to_ascii_lowercase()
                        .find("level:")
                        .or_else(|| after.find(" - "))
                        .unwrap_or(after.len());
                    let frag = &after[..end];
                    let def_c = if frag.contains('€') {
                        Currency::Eur
                    } else if frag.contains('$') {
                        Currency::Usd
                    } else {
                        Currency::Chips
                    };
                    parse_tournament_buyin_with_context(frag, def_c, false)
                } else {
                    ParsedBuyin::UNKNOWN
                };
                let fmt = detect_tournament_format_canonical(
                    Room::Winamax,
                    line0,
                    "",
                    has_seat_bounty,
                    pb.bounty_pool_cents,
                );
                (fmt, pb)
            }
            Room::Wpn if line0.starts_with("Game Hand #") || line0.starts_with("Hand #") => {
                if !line0.contains("Tournament #") {
                    return None;
                }
                let pb = parse_tournament_buyin(line0);
                let fmt = detect_tournament_format_canonical(
                    Room::Wpn,
                    line0,
                    "",
                    has_seat_bounty,
                    pb.bounty_pool_cents,
                );
                (fmt, pb)
            }
            Room::IPoker => {
                let mut pb = ParsedBuyin::UNKNOWN;
                let mut fmt_title = line0;
                for l in trimmed.lines().map(str::trim).filter(|l| !l.is_empty()).take(6) {
                    if let Some(bi_pos) = l.find("Buy-In:") {
                        let bi_part = l[bi_pos + 7..].trim().trim_end_matches(')');
                        pb = parse_tournament_buyin_with_context(bi_part, Currency::Chips, false);
                        fmt_title = l;
                        break;
                    }
                }
                if fmt_title == line0 {
                    if let Some(tpos) = line0.find("Tournament #") {
                        let (_, after_t) = split_tournament_header(&line0[tpos + "Tournament #".len()..]);
                        pb = parse_tournament_buyin(after_t);
                        fmt_title = after_t;
                    } else if let Some(tbl) = [line1, line2].into_iter().find(|l| l.contains("(Tournament:")) {
                        fmt_title = tbl;
                    } else {
                        return None;
                    }
                }
                let fmt = detect_tournament_format_canonical(
                    Room::IPoker,
                    fmt_title,
                    "",
                    has_seat_bounty,
                    pb.bounty_pool_cents,
                );
                (fmt, pb)
            }
            _ => {
                let tpos = line0.find("Tournament #")?;
                let after_t = &line0[tpos + "Tournament #".len()..];
                let (tid_str, slice) = split_tournament_header(after_t);
                let pb = parse_tournament_buyin(slice);
                let mut fmt = detect_tournament_format_canonical(
                    room,
                    slice,
                    "",
                    has_seat_bounty,
                    pb.bounty_pool_cents,
                );
                if fmt == GameFormat::Mtt
                    && matches!(room, Room::PokerStars | Room::AutopilotPoker)
                {
                    if let Some((tbl_name, tmax, _)) = parse_ps_table_line(line1) {
                        if tmax == 3 {
                            let chip_sum: i128 = trimmed
                                .lines()
                                .take(14)
                                .filter(|l| l.starts_with("Seat "))
                                .filter_map(|l| parse_ps_seat_line(l).map(|s| s.starting_stack as i128))
                                .sum();
                            if is_pokerstars_spin_and_go(
                                room,
                                line0,
                                &tbl_name,
                                tmax,
                                Some(tid_str),
                                chip_sum,
                            ) {
                                fmt = GameFormat::BlastSpin;
                            }
                        }
                    }
                }
                (fmt, pb)
            }
        }
    };

    if hint != crate::SourceFormatHint::None && new_fmt.is_tournament() {
        crate::apply_source_hint_fields(
            hint,
            room,
            &mut new_fmt,
            &mut pb.buyin_cents,
            &mut pb.bounty_pool_cents,
            &mut pb.currency,
            &mut pb.known,
        );
    } else {
        let existing_fmt = GameFormat::from_u8(existing.format);
        if existing_fmt == GameFormat::MysteryBounty
            && matches!(new_fmt, GameFormat::Mtt | GameFormat::Pko)
            && !(room == Room::PokerStars && has_seat_bounty)
        {
            new_fmt = GameFormat::MysteryBounty;
        } else if existing_fmt == GameFormat::Flipout
            && matches!(new_fmt, GameFormat::Mtt | GameFormat::Pko)
        {
            new_fmt = GameFormat::Flipout;
            if existing.buyin_cents == 0 && existing.buyin_is_known() {
                pb = ParsedBuyin {
                    buyin_cents: 0,
                    bounty_pool_cents: 0,
                    currency: Currency::from_u8(existing.buyin_currency),
                    known: true,
                };
            }
        } else if matches!(room, Room::PokerStars | Room::AutopilotPoker)
            && new_fmt == GameFormat::Mtt
            && matches!(
                existing_fmt,
                GameFormat::Pko | GameFormat::Satellite | GameFormat::BlastSpin
            )
        {
            new_fmt = existing_fmt;
        } else if new_fmt == GameFormat::Mtt
            && (matches!(existing_fmt, GameFormat::Pko | GameFormat::Satellite)
                || (existing_fmt == GameFormat::BattleRoyale && room == Room::GGPoker))
            && source_path.map_or(true, |p| {
                let p = p.trim().to_ascii_lowercase();
                [".zip", ".7z", ".rar", ".gz", ".tar"]
                    .iter()
                    .any(|ext| p.ends_with(ext))
            })
        {
            // Keep archive/pathless format hints (e.g. PKO filenames inside a zip; BattleRoyale GG-only).
            new_fmt = existing_fmt;
        }
    }

    if has_bounty_elim && new_fmt == GameFormat::Mtt {
        new_fmt = GameFormat::MysteryBounty;
    }

    let (final_buyin, final_bounty, final_cur, final_known) = if pb.known {
        (pb.buyin_cents, pb.bounty_pool_cents, pb.currency as u8, true)
    } else {
        (0, 0, Currency::Chips as u8, false)
    };

    let mut new_flags = existing.flags;
    if final_known || final_buyin > 0 {
        new_flags |= hand_flags::BUYIN_KNOWN;
    } else {
        new_flags &= !hand_flags::BUYIN_KNOWN;
    }
    if matches!(
        new_fmt,
        GameFormat::Pko | GameFormat::MysteryBounty | GameFormat::BattleRoyale
    ) || final_bounty > 0
        || has_seat_bounty
    {
        new_flags |= hand_flags::HAS_PKO;
    } else {
        let _ = existing_has_seat_bounty_or_pko;
        new_flags &= !hand_flags::HAS_PKO;
    }
    if has_bounty_elim {
        new_flags |= hand_flags::HAS_BOUNTY_ELIM;
    } else {
        new_flags &= !hand_flags::HAS_BOUNTY_ELIM;
    }

    let new_fmt_u8 = new_fmt as u8;
    if new_fmt_u8 != existing.format
        || final_buyin != existing.buyin_cents
        || final_bounty != existing.bounty_pool_cents
        || final_cur != existing.buyin_currency
        || new_flags != existing.flags
    {
        Some((new_fmt_u8, final_buyin, final_bounty, final_cur, new_flags))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{apply_source_format_hint, parse_hand_auto};
    use pd_model::canonicalize_and_verify;

    #[test]
    fn currency_markers_preserve_boundaries_and_precedence() {
        assert_eq!(detect_iso_currency("xUSD 10EUR RUB3"), None);
        assert_eq!(detect_iso_currency("cad-Usd границаEuR"), Some(Currency::Eur));
        assert_eq!(detect_iso_currency("rMb gbp RUR"), Some(Currency::Cny));
        assert_eq!(detect_iso_currency("EUR 5uSdT"), Some(Currency::Usdt));
        assert_eq!(detect_iso_currency("xCpCc1 CNY"), Some(Currency::Usdt));
        assert_eq!(detect_symbol_currency("$1 ca$2 $3"), Some(Currency::Cad));
        assert_eq!(detect_symbol_currency("c$1 r$2 $3"), Some(Currency::Brl));
        assert_eq!(detect_symbol_currency("r$1 €2"), Some(Currency::Eur));
    }

    #[test]
    fn canonical_gg_sharkscope_formats_and_buyins() {
        // 1. Bounty Blast-Off must be PKO, NOT BlastSpin
        assert_eq!(
            detect_tournament_format_canonical(Room::GGPoker, "Bounty Blast-Off $10.80", "TM", false, 0),
            GameFormat::Pko
        );
        // 2. Mystery Battle Royale -> BattleRoyale (with HAS_PKO propagated on canonicalize)
        assert_eq!(
            detect_tournament_format_canonical(Room::GGPoker, "Mystery Battle Royale $10", "BR", false, 0),
            GameFormat::BattleRoyale
        );
        // 3. Satellite targeting a Bounty tournament must stay Satellite and NOT absorb target $525 buy-in
        assert_eq!(
            detect_tournament_format_canonical(Room::GGPoker, "MEGA to $525 Bounty Hunters HR", "TM", false, 0),
            GameFormat::Satellite
        );
        let sat_pb = parse_tournament_buyin("MEGA to $525 Bounty Hunters HR");
        assert!(!sat_pb.known);
        assert_eq!(sat_pb.buyin_cents, 0);
        let sat_with_bi = parse_tournament_buyin("$55 MEGA to $525 Bounty Hunters HR");
        assert!(sat_with_bi.known);
        assert_eq!(sat_with_bi.buyin_cents, 5500);

        // 4. Flipout $0 known vs Flip & Go $20 known
        let flipout_pb = parse_tournament_buyin("Daily $100,000 #ThanksGG Flipout");
        assert!(flipout_pb.known);
        assert_eq!(flipout_pb.buyin_cents, 0);
        assert_eq!(
            detect_tournament_format_canonical(Room::GGPoker, "Daily $100,000 #ThanksGG Flipout", "TM", false, 0),
            GameFormat::Flipout
        );

        let flip_go_pb = parse_tournament_buyin("Flip & Go $20");
        assert!(flip_go_pb.known);
        assert_eq!(flip_go_pb.buyin_cents, 2000);
        assert_eq!(
            detect_tournament_format_canonical(Room::GGPoker, "Flip & Go $20", "TM", false, 0),
            GameFormat::Flipout
        );

        // 5. Showdown vs H2N4 explicit -NLH: Sunday Showdown
        assert_eq!(
            detect_tournament_format_canonical(Room::GGPoker, "Sunday Showdown $108 [Mystery Bounty]", "TM", false, 0),
            GameFormat::MysteryBounty
        );
        assert_eq!(
            detect_tournament_format_canonical(Room::GGPoker, "Sunday Showdown $108", "TM", false, 0),
            GameFormat::MysteryBounty
        );
        assert_eq!(
            detect_tournament_format_canonical(Room::GGPoker, "-NLH: Sunday Showdown [6-Max]", "TM", false, 0),
            GameFormat::Mtt
        );

        // 6. Hidden GG PKO brands verified against SharkScope
        for title in [
            "Daily Heater $215",
            "Friday Night Fight $54",
            "Thursday Throwdown $150",
            "Bounty Power Hour $25",
            "Sunday Power Hour $25",
            "Monday Hangover $32",
            "Super Six $66",
            "Tuesday Takedown $88",
        ] {
            assert_eq!(
                detect_tournament_format_canonical(Room::GGPoker, title, "TM", false, 0),
                GameFormat::Pko,
                "expected PKO for {title}"
            );
        }

        // 7. Mojibake CNY (`Â¥108`) -> Cny 10800 -> USD 1500c
        let cny_pb = parse_tournament_buyin("Zodiac Goat Bounty Â¥108");
        assert!(cny_pb.known);
        assert_eq!(cny_pb.currency, Currency::Cny);
        assert_eq!(cny_pb.buyin_cents, 10800);
        assert_eq!(cny_pb.currency.buyin_to_usd_cents(cny_pb.buyin_cents), 1500);
    }

    #[test]
    fn canonical_3part_pko_rub_source_hints_and_reclassify() {
        // 3-part PKO in both prize+bounty+fee and prize+fee+bounty orders
        let pb_winamax = parse_tournament_buyin("9€+9€+2€");
        assert!(pb_winamax.known);
        assert_eq!(pb_winamax.currency, Currency::Eur);
        assert_eq!(pb_winamax.buyin_cents, 2000);
        assert_eq!(pb_winamax.bounty_pool_cents, 900);

        let pb_swapped = parse_tournament_buyin("$15+$3+$15 USD");
        assert!(pb_swapped.known);
        assert_eq!(pb_swapped.currency, Currency::Usd);
        assert_eq!(pb_swapped.buyin_cents, 3300);
        assert_eq!(pb_swapped.bounty_pool_cents, 1500);

        // Pokerdom ₽1000 tournament -> Rub 100000
        let rub_hh = "\
Pokerdom Hand #44332211: Tournament #9911, ₽1000 Hold'em No Limit - Level I (50/100) - 2026/06/01 10:00:00 UTC
Table '9911 1' 6-max Seat #1 is the button
Seat 1: Ivan (10000 in chips)
Seat 2: Petr (10000 in chips)
Ivan: posts small blind 50
Petr: posts big blind 100
*** HOLE CARDS ***
Ivan: folds
Uncalled bet (50) returned to Petr
Petr collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
        let raw_rub = parse_hand_auto(rub_hh).expect("parse rub tournament");
        assert!(raw_rub.buyin_known);
        assert_eq!(raw_rub.buyin_currency, Currency::Rub);
        assert_eq!(raw_rub.buyin_cents, 100_000);

        // GG source path hints (`[mystery`, `__knockout`, non-sat)
        let gg_mtt = "\
Poker Hand #TM9990001: Tournament #777888, $100K Event Hold'em No Limit - Level1(100/200) - 2026/06/01 10:00:00
Table '1' 8-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 100
Villain: posts big blind 200
*** HOLE CARDS ***
Hero: folds
Uncalled bet (100) returned to Villain
Villain collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0
";
        let mut raw_hint = parse_hand_auto(gg_mtt).expect("parse GG MTT");
        assert_eq!(raw_hint.format, GameFormat::Mtt);
        assert!(!raw_hint.buyin_known);
        apply_source_format_hint(r"C:\Temp\gg_field\gg_[mystery]_100k.txt", &mut raw_hint);
        assert_eq!(raw_hint.format, GameFormat::MysteryBounty);

        let mut raw_ko_hint = parse_hand_auto(gg_mtt).expect("parse GG MTT 2");
        apply_source_format_hint(r"C:\Temp\gg_field\gg__knockout_event.txt", &mut raw_ko_hint);
        assert_eq!(raw_ko_hint.format, GameFormat::Pko);

        // Mystery Battle Royale end-to-end HAS_PKO check
        let gg_br = "\
Poker Hand #BR123456: Tournament #555444, Mystery Battle Royale $10 Hold'em No Limit - Level1(50/100) - 2026/06/01 10:00:00
Table '1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
        let raw_br = parse_hand_auto(gg_br).expect("parse BR");
        assert_eq!(raw_br.format, GameFormat::BattleRoyale);
        assert_eq!(raw_br.buyin_cents, 1000);
        let ch_br = canonicalize_and_verify(raw_br, 100, 1).expect("canon BR");
        assert_ne!(ch_br.hand_rec.flags & hand_flags::HAS_PKO, 0);
        assert_ne!(ch_br.hand_rec.flags & hand_flags::BUYIN_KNOWN, 0);

        // reclassify_raw_header MUST clear bogus legacy $525 and false HAS_PKO on MEGA satellite
        let gg_sat = "\
Poker Hand #TM888999: Tournament #444333, MEGA to $525 Bounty Hunters HR Hold'em No Limit - Level1(50/100) - 2026/06/01 10:00:00
Table '1' 8-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
        let ch_sat = canonicalize_and_verify(parse_hand_auto(gg_sat).expect("parse sat"), 101, 1)
            .expect("canon sat");
        let mut legacy_rec = ch_sat.hand_rec;
        legacy_rec.room_id = Room::GGPoker as u8;
        legacy_rec.format = GameFormat::Pko as u8;
        legacy_rec.buyin_cents = 52500;
        legacy_rec.flags |= hand_flags::HAS_PKO | hand_flags::BUYIN_KNOWN;
        let upd = reclassify_raw_header(Room::GGPoker, gg_sat, &legacy_rec)
            .expect("satellite must reclassify and clear false legacy fields");
        assert_eq!(upd.0, GameFormat::Satellite as u8);
        assert_eq!(upd.1, 0);
        assert_eq!(upd.4 & hand_flags::HAS_PKO, 0);
        assert_eq!(upd.4 & hand_flags::BUYIN_KNOWN, 0);

        // SourceFormatHint: H2N3-stripped GG filenames & field directories
        let stripped_flipout = "\
PokerStars Hand #4790517764: Tournament #222831110, $95000.00+$5000.00 USD Hold'em No Limit - Level I (500/1000) - 2025/08/11 11:48:14
Table '660' 8-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 500
Villain: posts big blind 1000
*** HOLE CARDS ***
Hero: folds
Uncalled bet (500) returned to Villain
Villain collected 1000 from pot
*** SUMMARY ***
Total pot 1000 | Rake 0
";
        let mut rh_flip = parse_hand_auto(stripped_flipout).expect("parse stripped flipout");
        apply_source_format_hint(
            r"C:\Temp\gg\GG20250811-0845 - Daily 100,000 #ThanksGG Flipout.txt",
            &mut rh_flip,
        );
        assert_eq!(rh_flip.format, GameFormat::Flipout);
        assert_eq!(rh_flip.buyin_cents, 0);
        assert!(rh_flip.buyin_known);

        let stripped_15 = "\
PokerStars Hand #5288089600: Tournament #244745502, $14.25+$0.75 USD Hold'em No Limit - Level I (500/1000) - 2025/12/04 00:54:27
Table '797' 8-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 500
Villain: posts big blind 1000
*** HOLE CARDS ***
Hero: folds
Uncalled bet (500) returned to Villain
Villain collected 1000 from pot
*** SUMMARY ***
Total pot 1000 | Rake 0
";
        let mut rh_wb = parse_hand_auto(stripped_15).expect("parse wonderbox");
        apply_source_format_hint(
            r"C:\Temp\gg\GG20251203-1822 - 36-KO 15 Wednesday Wonderbox [Mystery Bounty].txt",
            &mut rh_wb,
        );
        assert_eq!(rh_wb.format, GameFormat::MysteryBounty);
        assert_eq!(rh_wb.buyin_cents, 1500);

        let mut rh_bloff = parse_hand_auto(stripped_15).expect("parse blastoff");
        apply_source_format_hint(
            r"C:\Temp\gg\GG20250831-1414 - WSOP Online 15 Bounty BLASTOFF [Big Bounties].txt",
            &mut rh_bloff,
        );
        assert_eq!(rh_bloff.format, GameFormat::Pko);

        let mut rh_sat = parse_hand_auto(stripped_15).expect("parse mega sat");
        apply_source_format_hint(
            r"C:\Temp\gg\GG20251214-1801 - 5 MEGA to The Weekender Bounty Closer, 250 Seats.txt",
            &mut rh_sat,
        );
        assert_eq!(rh_sat.format, GameFormat::Satellite);

        let mut rh_field_mys = parse_hand_auto(stripped_15).expect("parse field mystery");
        rh_field_mys.format = GameFormat::Pko;
        apply_source_format_hint(
            r"C:\Temp\gg_field\$1050__Mystery\20250101_tour.txt",
            &mut rh_field_mys,
        );
        assert_eq!(rh_field_mys.format, GameFormat::MysteryBounty);

        assert_eq!(
            crate::detect_source_format_hint(r"C:\Temp\test_showdown.txt"),
            crate::SourceFormatHint::None
        );
    }

    #[test]
    fn reclassify_raw_header_with_source_preserves_and_upgrades_stripped_h2n_headers() {
        let stripped_15 = "\
PokerStars Hand #5288089600: Tournament #244745502, $14.25+$0.75 USD Hold'em No Limit - Level I (500/1000) - 2025/12/04 00:54:27
Table '797' 8-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 500
Villain: posts big blind 1000
*** HOLE CARDS ***
Hero: folds
Uncalled bet (500) returned to Villain
Villain collected 1000 from pot
*** SUMMARY ***
Total pot 1000 | Rake 0
";
        let wonderbox_path =
            r"C:\Temp\gg\GG20251203-1822 - 36-KO 15 Wednesday Wonderbox [Mystery Bounty].txt";

        // 1. Legacy MTT hand with Wonderbox source path upgrades -> MysteryBounty + HAS_PKO
        let mut ch_wb =
            canonicalize_and_verify(parse_hand_auto(stripped_15).unwrap(), 1, 1).unwrap();
        assert_eq!(ch_wb.hand_rec.format, GameFormat::Mtt as u8);
        let upd = reclassify_raw_header_with_source(
            Room::PokerStars,
            Some(wonderbox_path),
            stripped_15,
            &ch_wb.hand_rec,
        )
        .expect("expected MysteryBounty upgrade");
        assert_eq!(upd.0, GameFormat::MysteryBounty as u8);
        assert_eq!(upd.1, 1500);
        assert_ne!(upd.4 & hand_flags::HAS_PKO, 0);

        // Second pass on updated record is idempotent (None)
        ch_wb.hand_rec.format = upd.0;
        ch_wb.hand_rec.buyin_cents = upd.1;
        ch_wb.hand_rec.bounty_pool_cents = upd.2;
        ch_wb.hand_rec.buyin_currency = upd.3;
        ch_wb.hand_rec.flags = upd.4;
        assert!(reclassify_raw_header_with_source(
            Room::PokerStars,
            Some(wonderbox_path),
            stripped_15,
            &ch_wb.hand_rec,
        )
        .is_none());

        // 2. Compacted / upload_id=0 (source_path=None) preserves existing MysteryBounty
        assert!(reclassify_raw_header_with_source(
            Room::PokerStars,
            None,
            stripped_15,
            &ch_wb.hand_rec,
        )
        .is_none());

        // 3. Compacted Flipout preserves $0 known buy-in over H2N3's fake $95k+$5k header
        let fake_flipout = stripped_15.replace("$14.25+$0.75", "$95000+$5000");
        let mut rh_flip = parse_hand_auto(&fake_flipout).unwrap();
        apply_source_format_hint(
            r"C:\Temp\gg\GG20250405-0845 - Daily 100,000 #ThanksGG Flipout.txt",
            &mut rh_flip,
        );
        let ch_flip = canonicalize_and_verify(rh_flip, 2, 1).unwrap();
        assert!(reclassify_raw_header_with_source(
            Room::PokerStars,
            None,
            &fake_flipout,
            &ch_flip.hand_rec,
        )
        .is_none());

        // 4. Explicit GG titled MEGA satellite still fixes bogus legacy Pko -> Satellite + clears $525
        let gg_sat = "\
Poker Hand #TM9911001: Tournament #55001, MEGA to $525 Bounty Hunters Hold'em No Limit - Level1(50/100) - 2026/06/01 10:00:00
Table '55001 1' 6-max Seat #1 is the button
Seat 1: Hero (10000 in chips)
Seat 2: Villain (10000 in chips)
Hero: posts small blind 50
Villain: posts big blind 100
*** HOLE CARDS ***
Hero: folds
Uncalled bet (50) returned to Villain
Villain collected 100 from pot
*** SUMMARY ***
Total pot 100 | Rake 0
";
        let mut ch_sat = canonicalize_and_verify(parse_hand_auto(gg_sat).unwrap(), 3, 1).unwrap();
        ch_sat.hand_rec.format = GameFormat::Pko as u8;
        ch_sat.hand_rec.buyin_cents = 52500;
        ch_sat.hand_rec.flags |= hand_flags::BUYIN_KNOWN | hand_flags::HAS_PKO;
        let fix = reclassify_raw_header_with_source(Room::GGPoker, None, gg_sat, &ch_sat.hand_rec)
            .expect("expected Satellite fix");
        assert_eq!(fix.0, GameFormat::Satellite as u8);
        assert_eq!(fix.1, 0);
        assert_eq!(fix.4 & hand_flags::BUYIN_KNOWN, 0);
        assert_eq!(fix.4 & hand_flags::HAS_PKO, 0);

        // 5. Folder-imported / compacted 3-part H2N3 Mystery Bounty ($500+$500+$50) must NOT downgrade MysteryBounty -> Pko
        let pko_raw = stripped_15.replace("$14.25+$0.75", "$500+$500+$50");
        let mut rh_mys3 = parse_hand_auto(&pko_raw).unwrap();
        rh_mys3.format = GameFormat::MysteryBounty;
        let ch_mys3_ps = canonicalize_and_verify(rh_mys3.clone(), 4, 1).unwrap();
        assert!(reclassify_raw_header_with_source(
            Room::PokerStars,
            None,
            &pko_raw,
            &ch_mys3_ps.hand_rec,
        )
        .is_none());

        let gg_pko_3 = gg_sat
            .replace("MEGA to $525 Bounty Hunters", "$500+$500+$50 Event")
            .replace("#TM9911001", "#TM9911002");
        let mut rh_mys3_gg = parse_hand_auto(&gg_pko_3).unwrap();
        rh_mys3_gg.format = GameFormat::MysteryBounty;
        let ch_mys3_gg = canonicalize_and_verify(rh_mys3_gg, 5, 1).unwrap();
        assert!(reclassify_raw_header_with_source(
            Room::GGPoker,
            None,
            &gg_pko_3,
            &ch_mys3_gg.hand_rec,
        )
        .is_none());

        // 6. Native GGPoker compacted $0 Flipout preserves Flipout + $0 known
        let gg_flip_raw = gg_sat
            .replace("MEGA to $525 Bounty Hunters", "Special Event")
            .replace("#TM9911001", "#TM9911003");
        let mut rh_flip_gg = parse_hand_auto(&gg_flip_raw).unwrap();
        apply_source_format_hint(r"C:\Temp\gg\Daily Flipout.txt", &mut rh_flip_gg);
        let ch_flip_gg = canonicalize_and_verify(rh_flip_gg, 6, 1).unwrap();
        assert!(reclassify_raw_header_with_source(
            Room::GGPoker,
            None,
            &gg_flip_raw,
            &ch_flip_gg.hand_rec,
        )
        .is_none());

        // 7. CAD ISO currency precedence over '$' symbol + converter trailing `USD` must NOT clobber unambiguous `¥`/`€` + Charity remains UNKNOWN
        let pb_cad = parse_tournament_buyin("$10+$1 CAD");
        assert!(pb_cad.known);
        assert_eq!(pb_cad.currency, Currency::Cad);
        assert_eq!(pb_cad.buyin_cents, 1100);
        assert_eq!(pb_cad.currency.buyin_to_usd_cents(pb_cad.buyin_cents), 803);

        let pb_ps_cny = parse_tournament_buyin("¥843.60+¥44.40 USD");
        assert!(pb_ps_cny.known);
        assert_eq!(pb_ps_cny.currency, Currency::Cny);
        assert_eq!(pb_ps_cny.buyin_cents, 88800);
        assert_eq!(pb_ps_cny.currency.buyin_to_usd_cents(pb_ps_cny.buyin_cents), 12333);

        let pb_ps_eur = parse_tournament_buyin("€20+€2 USD");
        assert!(pb_ps_eur.known);
        assert_eq!(pb_ps_eur.currency, Currency::Eur);
        assert_eq!(pb_ps_eur.buyin_cents, 2200);

        let pb_charity_1 = parse_tournament_buyin("0 Благотворительный Турнир, без рейка");
        assert!(!pb_charity_1.known);
        let pb_charity_2 = parse_tournament_buyin("0 Поможем детям вместе с ПОКЕРОК");
        assert!(!pb_charity_2.known);

        // 8. Spin markers across rooms + iPoker Mysterium / Eliminator + GG / iPoker / PS summary parsers
        assert_eq!(
            detect_tournament_format_canonical(Room::Wpn, "Jackpot Poker $15", "", false, 0),
            GameFormat::BlastSpin
        );
        assert_eq!(
            detect_tournament_format_canonical(Room::Chico, "Windfall $10", "", false, 0),
            GameFormat::BlastSpin
        );
        assert_eq!(
            detect_tournament_format_canonical(Room::Unknown, "PartyPoker SPINS Ultra $5", "", false, 0),
            GameFormat::BlastSpin
        );
        assert_eq!(
            detect_tournament_format_canonical(Room::IPoker, "€30 MIDWEEK MYSTERIUM", "", false, 0),
            GameFormat::MysteryBounty
        );
        assert_eq!(
            detect_tournament_format_canonical(Room::IPoker, "€10 ELIMINATOR", "", false, 0),
            GameFormat::Pko
        );

        let gg_sum_txt = "\
Tournament #326025542, Spin&Gold #4, Hold'em No Limit
Buy-in: $50
3 Players
Total Prize Pool: $500
Tournament started 2026/11/09 05:11:51
1st : Hero, $400
2nd : Villain1, $100
You finished in 1st place.
";
        let gg_sum = parse_gg_tournament_summary(gg_sum_txt).expect("GG Spin&Gold summary");
        assert_eq!(gg_sum.room, Room::GGPoker);
        assert_eq!(gg_sum.tournament_id, "326025542");
        assert_eq!(gg_sum.tournament_hash, compute_tournament_hash(Room::GGPoker, "326025542"));
        assert_eq!(gg_sum.format, Some(GameFormat::BlastSpin));
        assert_eq!(gg_sum.buyin_cents, Some(5000));
        assert_eq!(gg_sum.buyin_currency, Currency::Usd as u8);
        assert_eq!(gg_sum.players_count, Some(3));
        assert_eq!(gg_sum.total_prize_pool_cents, Some(50000));
        assert_eq!(gg_sum.multiplier_x100, Some(1000));
        assert_eq!(gg_sum.hero_place, Some(1));
        assert_eq!(gg_sum.hero_prize_cents, Some(40000));
        assert!(gg_sum.started_at_ts.unwrap_or(0) > 0);

        let gg_3rd_sum = parse_gg_tournament_summary(
            "Tournament #326025543, Spin&Gold #4, Hold'em No Limit\nBuy-in: $50\n3 Players\nTotal Prize Pool: $100\nTournament started 2026/11/09 05:11:51\n1st : Villain, $100\nYou finished in 3rd place.\n"
        ).expect("GG 3rd place");
        assert_eq!(gg_3rd_sum.hero_place, Some(3));
        assert_eq!(gg_3rd_sum.hero_prize_cents, Some(0));
        assert_eq!(gg_3rd_sum.multiplier_x100, Some(200));

        let ip_gen_xml = "\
<general>
  <nickname>HeroIP</nickname>
  <tournamentcode>812345678</tournamentcode>
  <tournamentname>Twister €10 SNG</tournamentname>
  <buyin>€9.30+€0.70</buyin>
  <currency>USD</currency>
  <tournamentcurrency>EUR</tournamentcurrency>
  <rewarddrawn>€200</rewarddrawn>
  <place>1</place>
  <win>€200</win>
  <startdate>2026-11-10 14:22:00</startdate>
</general>";
        let ip_sum = parse_ipoker_xml_tournament_summary(ip_gen_xml).expect("iPoker Twister XML summary");
        assert_eq!(ip_sum.room, Room::IPoker);
        assert_eq!(ip_sum.tournament_id, "812345678");
        assert_eq!(ip_sum.format, Some(GameFormat::BlastSpin));
        assert_eq!(ip_sum.buyin_cents, Some(1000));
        assert_eq!(ip_sum.buyin_currency, Currency::Eur as u8);
        assert_eq!(ip_sum.total_prize_pool_cents, Some(20000));
        assert_eq!(ip_sum.multiplier_x100, Some(2000));
        assert_eq!(ip_sum.hero_place, Some(1));
        assert_eq!(ip_sum.hero_prize_cents, Some(20000));

        let ps_won = parse_ps_winner_summary(
            "Hero wins the tournament and receives $2.00 - congratulations!\n",
            Room::PokerStars,
            "390011223",
            "$0.92+$0.08 USD",
            100,
            Currency::Usd as u8,
            GameFormat::BlastSpin,
            Some("Hero"),
            1_793_546_000,
        )
        .expect("PS winner summary");
        assert_eq!(ps_won.multiplier_x100, Some(200));
        assert_eq!(ps_won.hero_place, None, "winner-only HH line must never set hero_place (would skew ROI to 100%)");
        assert_eq!(ps_won.hero_prize_cents, None, "winner-only HH line must never set hero_prize_cents");

        let ps_lost = parse_ps_winner_summary(
            "Villain wins the tournament and receives $3.00 - congratulations!\n",
            Room::PokerStars,
            "390011224",
            "$0.92+$0.08 USD",
            100,
            Currency::Usd as u8,
            GameFormat::BlastSpin,
            Some("Hero"),
            1_793_546_100,
        )
        .expect("PS non-hero winner summary");
        assert_eq!(ps_lost.multiplier_x100, Some(300));
        assert_eq!(ps_lost.hero_place, None);
        assert_eq!(ps_lost.hero_prize_cents, None);
    }

    #[test]
    fn extract_tournament_id_buyin_raw_and_clean_title_all_rooms() {
        // 1. PokerStars PKO ($9.72+$9.72+$2.16 USD) -> ID + breakdown buyin, title deduplicated to None
        let ps_pko = "\
PokerStars Hand #746658986548: Tournament #991122334, $9.72+$9.72+$2.16 USD Hold'em No Limit - Level I (200/400) - 2026/11/13 17:36:00 UTC
Table '991122334 12' 9-max Seat #1 is the button";
        let ps_tid = extract_tournament_id_from_raw(Room::PokerStars, ps_pko);
        let ps_bi = extract_tournament_buyin_raw_from_raw(Room::PokerStars, ps_pko);
        let ps_raw_title = extract_tournament_title_from_raw(Room::PokerStars, ps_pko);
        assert_eq!(ps_tid.as_deref(), Some("991122334"));
        assert_eq!(ps_bi.as_deref(), Some("$9.72+$9.72+$2.16"));
        assert_eq!(
            clean_tournament_display_title(ps_raw_title.as_deref(), ps_tid.as_deref(), ps_bi.as_deref()),
            None
        );

        // 2. PokerStars Freezeout ($10+$1 USD)
        let ps_free = "PokerStars Hand #123: Tournament #555, $10+$1 USD Hold'em No Limit - Level IV (150/300) - 2026/11/13 17:00:00 UTC";
        assert_eq!(extract_tournament_id_from_raw(Room::PokerStars, ps_free).as_deref(), Some("555"));
        assert_eq!(extract_tournament_buyin_raw_from_raw(Room::PokerStars, ps_free).as_deref(), Some("$10+$1"));
        assert_eq!(
            clean_tournament_display_title(
                extract_tournament_title_from_raw(Room::PokerStars, ps_free).as_deref(),
                Some("555"),
                Some("$10+$1"),
            ),
            None
        );

        // 3. GGPoker PKO & Mystery
        let gg_pko = "Poker Hand #TM482910234: Tournament #887766, Bounty Hunters Daily Main $54 Hold'em No Limit - Level5(100/200) - 2026/11/13 17:00:00";
        assert_eq!(extract_tournament_id_from_raw(Room::GGPoker, gg_pko).as_deref(), Some("887766"));
        assert_eq!(
            clean_tournament_display_title(
                extract_tournament_title_from_raw(Room::GGPoker, gg_pko).as_deref(),
                Some("887766"),
                None,
            ).as_deref(),
            Some("Bounty Hunters Daily Main $54")
        );

        let gg_mys = "Poker Hand #TM482910235: Tournament #887767, Mystery Bounty Main Event $108 Hold'em No Limit - Level8(500/1000) - 2026/11/13 17:00:00";
        assert_eq!(extract_tournament_id_from_raw(Room::GGPoker, gg_mys).as_deref(), Some("887767"));
        assert_eq!(
            extract_tournament_title_from_raw(Room::GGPoker, gg_mys).as_deref(),
            Some("Mystery Bounty Main Event $108")
        );

        // 4. Winamax
        let wmx = "Winamax Poker - Tournament \"AFTER WORK\" buyIn: 18€ + 2€ level: 4 - HandId: #12345-1-1700000000 - Holdem no limit (100/200) - 2026/11/13 17:00:00 UTC";
        assert_eq!(extract_tournament_buyin_raw_from_raw(Room::Winamax, wmx).as_deref(), Some("18€+2€"));
        assert_eq!(
            clean_tournament_display_title(
                extract_tournament_title_from_raw(Room::Winamax, wmx).as_deref(),
                None,
                Some("18€+2€"),
            ).as_deref(),
            Some("AFTER WORK")
        );

        // 5. 888poker
        let p888 = "#Game No : 987654\n***** 888poker Hand History for Game 987654 *****\n$100/$200 Blinds No Limit Holdem - *** 13 11 2026 17:00:00\nTournament #123456 $15+$1.50 Mystery Bounty - Table #1 9 Max (Real Money)";
        assert_eq!(extract_tournament_id_from_raw(Room::Poker888, p888).as_deref(), Some("123456"));
        assert_eq!(extract_tournament_buyin_raw_from_raw(Room::Poker888, p888).as_deref(), Some("$15+$1.50"));
        assert_eq!(
            extract_tournament_title_from_raw(Room::Poker888, p888).as_deref(),
            Some("$15+$1.50 Mystery Bounty")
        );

        // 6. CoinPoker
        let cp = "CoinPoker Hand #441122: Hold'em No Limit (200/400 ante 50) 2026/11/13 17:00:00\nTournament 'CSOP #12 PKO' '998877' $50+$50+$8\nTable '1' 8-max Seat #1 is the button";
        assert_eq!(extract_tournament_id_from_raw(Room::CoinPoker, cp).as_deref(), Some("998877"));
        assert_eq!(extract_tournament_buyin_raw_from_raw(Room::CoinPoker, cp).as_deref(), Some("$50+$50+$8"));
        assert_eq!(
            extract_tournament_title_from_raw(Room::CoinPoker, cp).as_deref(),
            Some("CSOP #12 PKO")
        );

        // 7. iPoker XML & $0+$0 filtering
        let ip = "<session><general><tournamentcode>445566</tournamentcode><tournamentname>Fists of Fury €20</tournamentname><buyin>€18.50+€1.50</buyin></general></session>";
        assert_eq!(extract_tournament_id_from_raw(Room::IPoker, ip).as_deref(), Some("445566"));
        assert_eq!(extract_tournament_buyin_raw_from_raw(Room::IPoker, ip).as_deref(), Some("€18.50+€1.50"));
        assert_eq!(extract_tournament_title_from_raw(Room::IPoker, ip).as_deref(), Some("Fists of Fury €20"));

        let zero_ps = "PokerStars Hand #1: Tournament #2, $0+$0 USD Hold'em No Limit - Level I (10/20)";
        assert_eq!(extract_tournament_buyin_raw_from_raw(Room::PokerStars, zero_ps), None);
        assert_eq!(clean_tournament_display_title(Some("$0+$0 USD"), Some("2"), None), None);
    }

    #[test]
    fn ipoker_utf8_cyrillic_crossing_byte_2048_never_panics() {
        // Place a 2-byte UTF-8 character (`я`) strictly across byte index 2047..2049 inside an iPoker XML header.
        let prefix = "<session><general><tournamentname>Test </tournamentname><note>";
        let pad_len = 2047 - prefix.len();
        let mut xml = String::from(prefix);
        xml.push_str(&"a".repeat(pad_len));
        xml.push('я');
        xml.push_str("</note><gametype>Holdem NL 10/20</gametype></general></session>");
        assert!(!xml.is_char_boundary(2048), "test setup must straddle byte 2048");

        let existing = pd_model::HandRec {
            hand_uid: 0,
            dedup_key: 0,
            timestamp_utc: 0,
            sb_units: 0,
            bb_units: 0,
            ante_units: 0,
            straddle_units: 0,
            rake_units: 0,
            splash_units: 0,
            event_offset: 0,
            upload_id: 0,
            flags: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            event_count: 0,
            tournament_level: 0,
            room_id: Room::IPoker as u8,
            game_type: pd_model::GameType::Nlh as u8,
            format: GameFormat::Cash as u8,
            currency: Currency::Eur as u8,
            table_max: 6,
            n_players: 2,
            button_seat: 1,
            num_boards: 0,
            board_lens: [0; 3],
            buyin_currency: Currency::Eur as u8,
            boards: [0xFF; 15],
            _pad1: 0,
            board_texture_bits: 0,
            raw_entry_idx: 0,
        };

        let _res = reclassify_raw_header_with_source(
            Room::IPoker,
            None,
            &xml,
            &existing,
        );
    }
}

// ============================================================================
// Parsed Tournament Summaries (GGPoker .txt, iPoker XML <general>, PS winner line)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedTournamentSummary {
    pub room: Room,
    pub tournament_id: String,
    pub tournament_hash: u64,
    pub title: String,
    pub format: Option<GameFormat>,
    pub buyin_cents: Option<u32>,
    pub rake_cents: Option<u32>,
    pub buyin_currency: u8,
    pub players_count: Option<u32>,
    pub total_prize_pool_cents: Option<u64>,
    pub multiplier_x100: Option<u32>,
    pub hero_name: String,
    pub hero_place: Option<u32>,
    pub hero_prize_cents: Option<u64>,
    pub started_at_ts: Option<i64>,
}

#[inline]
fn compute_spin_multiplier_x100(
    format: Option<GameFormat>,
    total_prize_pool_cents: Option<u64>,
    buyin_cents: Option<u32>,
) -> Option<u32> {
    if format != Some(GameFormat::BlastSpin) {
        return None;
    }
    let pp = total_prize_pool_cents?;
    let bi = buyin_cents? as u64;
    if pp == 0 || bi == 0 {
        return None;
    }
    let m = (pp.saturating_mul(100) + bi / 2) / bi;
    u32::try_from(m.max(1)).ok()
}

fn parse_money_cents(raw: &str) -> Option<u64> {
    let u = parse_units(raw.trim())?;
    if u < 0 {
        return None;
    }
    Some((u / 100) as u64)
}

fn parse_leading_place(tok: &str) -> Option<u32> {
    // "4,000th" must not match another player's fourth-place payout.
    let digits = tok.trim_start().split(|c: char| !c.is_ascii_digit() && c != ',').next()?;
    let mut groups = digits.split(',');
    let first = groups.next()?;
    let mut place = first.parse::<u32>().ok()?;
    for group in groups {
        if first.len() > 3 || group.len() != 3 {
            return None;
        }
        place = place.checked_mul(1000)?.checked_add(group.parse::<u32>().ok()?)?;
    }
    (place > 0).then_some(place)
}

fn is_single_money_token(s: &str) -> bool {
    let mut t = s.trim();
    if let Some((_, rest)) = pd_model::strip_leading_currency(t) {
        t = rest;
    }
    let mark = |c: char| pd_model::is_currency_symbol(c) || matches!(c, ' ' | '\u{00a0}');
    let t = t.trim_matches(mark);
    let (int_part, frac) = match t.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (t, None),
    };
    if frac.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit())) {
        return false;
    }
    let mut groups = int_part.split(',');
    let first = groups.next().unwrap_or("");
    let rest: Vec<&str> = groups.collect();
    let digits = |g: &str| g.bytes().all(|b| b.is_ascii_digit());
    if rest.is_empty() {
        return digits(first) && (!first.is_empty() || frac.is_some());
    }
    // Match parse_units: a single comma with one or two following digits is
    // decimal, not the comma separating the player name from the prize.
    if frac.is_none() && rest.len() == 1 && (1..=2).contains(&rest[0].len()) {
        return !first.is_empty() && digits(first) && digits(rest[0]);
    }
    (1..=3).contains(&first.len())
        && digits(first)
        && rest.iter().all(|g| g.len() == 3 && digits(g))
}

/// Split placement remainder (`Hero, $10,000`) into `(nick, prize_cents)` at the leftmost comma
/// leaving a valid thousands-grouped money token so both commas in nicknames and `$10,000` work.
fn split_placement_name_prize(rhs: &str) -> Option<(&str, u64)> {
    for (i, _) in rhs.match_indices(',') {
        let prize_clean = normalize_currency_mojibake(rhs[i + 1..].trim());
        if is_single_money_token(prize_clean.as_ref()) {
            if let Some(cents) = parse_money_cents(prize_clean.as_ref()) {
                return Some((&rhs[..i], cents));
            }
        }
    }
    let (who, prize_raw) = rhs.rsplit_once(',')?;
    let prize_clean = normalize_currency_mojibake(prize_raw.trim());
    parse_money_cents(prize_clean.as_ref()).map(|cents| (who, cents))
}

/// Parse a GGPoker / Spin&Gold tournament summary text block:
/// `Tournament #326025542, Spin&Gold #4, Hold'em No Limit`
pub fn parse_gg_tournament_summary(text: &str) -> Option<ParsedTournamentSummary> {
    parse_gg_summary_block(text, false)
}

pub(crate) fn parse_gg_summary_block(text: &str, truncated: bool) -> Option<ParsedTournamentSummary> {
    let trimmed = text.trim_start_matches('\u{FEFF}').trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut lines = trimmed.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let after_t = first.strip_prefix("Tournament #")?;
    if first.contains("Hand #") {
        return None;
    }
    let tid_end = after_t
        .find(|c: char| c == ',' || c.is_whitespace())
        .unwrap_or(after_t.len());
    let tournament_id = after_t[..tid_end].trim().to_string();
    if tournament_id.is_empty() {
        return None;
    }
    let raw_after_tid = after_t[tid_end..].trim_start_matches(',').trim();
    let title = normalize_currency_mojibake(trim_title_at_game_or_level(raw_after_tid))
        .trim_end_matches(',')
        .trim()
        .to_string();
    let format = Some(detect_tournament_format_canonical(
        Room::GGPoker,
        if title.is_empty() { raw_after_tid } else { &title },
        "",
        false,
        0,
    ));

    let mut buyin_cents: Option<u32> = None;
    let mut rake_cents: Option<u32> = None;
    let mut buyin_currency: u8 = Currency::Usd as u8;
    let mut saw_buyin_cur = false;
    let mut players_count: Option<u32> = None;
    let mut total_prize_pool_cents: Option<u64> = None;
    let mut started_at_ts: Option<i64> = None;
    let mut hero_place: Option<u32> = None;
    let mut finish_payout = None;
    let mut placements = Vec::new();

    for l in lines {
        let lo = l.to_ascii_lowercase();
        if let Some(rest) = l.strip_prefix("Buy-in:").or_else(|| l.strip_prefix("Buy-In:")) {
            let clean = normalize_currency_mojibake(rest.trim());
            let pb = parse_tournament_buyin(clean.as_ref());
            if pb.known || pb.buyin_cents > 0 {
                buyin_cents = Some(pb.buyin_cents.max(0) as u32);
                buyin_currency = pb.currency as u8;
                saw_buyin_cur = true;
                // GG lists the prize contribution first. Removing it and the
                // bounty leaves the fee for either three-part ordering.
                rake_cents = clean.split_once('+').and_then(|(prize, _)| {
                    let prize = u32::try_from(parse_money_cents(prize)?).ok()?;
                    buyin_cents?.checked_sub(prize)?.checked_sub(pb.bounty_pool_cents as u32)
                });
            }
            continue;
        }
        if lo.ends_with("players") || lo.ends_with("player") {
            if let Some(n) = l
                .split_whitespace()
                .next()
                .and_then(|t| t.replace(',', "").parse::<u32>().ok())
            {
                players_count = Some(n);
                continue;
            }
        }
        if let Some(rest) = l.strip_prefix("Total Prize Pool:") {
            let clean = normalize_currency_mojibake(rest.trim());
            if !saw_buyin_cur {
                if let Some(cur) = detect_symbol_currency(clean.as_ref())
                    .or_else(|| detect_iso_currency(clean.as_ref()))
                {
                    buyin_currency = cur as u8;
                }
            }
            if let Some(cents) = parse_money_cents(clean.as_ref()) {
                total_prize_pool_cents = Some(cents);
            }
            continue;
        }
        if lo.starts_with("tournament started ") {
            let ts = parse_timestamp_utc(l);
            if ts > 0 {
                started_at_ts = Some(ts);
            }
            continue;
        }
        if let Some(rest) = l.strip_prefix("You finished in ") {
            let place_tok = rest.split_whitespace().next().unwrap_or("");
            if let Some(p) = parse_leading_place(place_tok) {
                hero_place = Some(p);
                finish_payout = match rest.split_once(" and won ") {
                    Some((_, raw)) => {
                        let amount = raw.trim().trim_end_matches(['.', '!']);
                        parse_money_cents(&normalize_currency_mojibake(amount))
                    }
                    // An unlisted finish means $0 only if no payouts were skipped.
                    None if !truncated => Some(0),
                    None => None,
                };
            }
            continue;
        }
        if let Some((rank_tok, rhs)) = l.split_once(':') {
            if let Some(place) = parse_leading_place(rank_tok) {
                if let Some((who_raw, cents)) = split_placement_name_prize(rhs) {
                    placements.push((place, who_raw.trim(), cents));
                }
            }
        }
    }

    let mut hero_name = String::new();
    let mut hero_prize_cents = finish_payout;
    if let Some(&(place, who, cents)) = placements
        .iter()
        .find(|(_, w, _)| w.eq_ignore_ascii_case("Hero"))
        .or_else(|| placements.iter().find(|(p, _, _)| Some(*p) == hero_place))
    {
        hero_name = who.to_owned();
        hero_place.get_or_insert(place);
        hero_prize_cents = Some(cents);
    }

    let multiplier_x100 = compute_spin_multiplier_x100(format, total_prize_pool_cents, buyin_cents);
    Some(ParsedTournamentSummary {
        room: Room::GGPoker,
        tournament_hash: compute_tournament_hash(Room::GGPoker, &tournament_id),
        tournament_id,
        title,
        format,
        buyin_cents,
        rake_cents,
        buyin_currency,
        players_count,
        total_prize_pool_cents,
        multiplier_x100,
        hero_name,
        hero_place,
        hero_prize_cents,
        started_at_ts,
    })
}

fn extract_xml_tag_text(xml: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    if let Some(s) = xml.find(&open) {
        let after = &xml[s + open.len()..];
        if let Some(e) = after.find(&close) {
            return after[..e].trim().to_string();
        }
    }
    String::new()
}

/// Parse an iPoker XML `<general>...</general>` tournament summary header (extracting Twister
/// `<rewarddrawn>`, `<place>`, `<win>`, and `<tournamentcurrency>` with EUR priority).
pub fn parse_ipoker_xml_tournament_summary(general_xml: &str) -> Option<ParsedTournamentSummary> {
    let tid = extract_xml_tag_text(general_xml, "tournamentcode");
    if tid.is_empty() || tid == "0" {
        return None;
    }
    let title_raw = extract_xml_tag_text(general_xml, "tournamentname");
    let title = normalize_currency_mojibake(&title_raw).into_owned();
    let hero_name = extract_xml_tag_text(general_xml, "nickname");
    let tcur_tag = currency_from_code(&extract_xml_tag_text(general_xml, "tournamentcurrency"));
    let sess_cur = currency_from_code(&extract_xml_tag_text(general_xml, "currency"));
    let cur = if tcur_tag != Currency::Chips {
        tcur_tag
    } else if sess_cur != Currency::Chips {
        sess_cur
    } else {
        Currency::Eur
    };

    let buyin_raw = {
        let b = extract_xml_tag_text(general_xml, "buyin");
        if b.is_empty() {
            extract_xml_tag_text(general_xml, "totalbuyin")
        } else {
            b
        }
    };
    let pb = parse_tournament_buyin_with_context(&buyin_raw, cur, !buyin_raw.is_empty());
    let buyin_cents = (pb.known || pb.buyin_cents > 0).then(|| pb.buyin_cents.max(0) as u32);
    let buyin_currency = if pb.currency != Currency::Chips {
        pb.currency as u8
    } else {
        cur as u8
    };

    let format = Some(detect_tournament_format_canonical(
        Room::IPoker,
        &title,
        "",
        false,
        pb.bounty_pool_cents,
    ));

    let reward_raw = extract_xml_tag_text(general_xml, "rewarddrawn");
    let total_prize_pool_cents = parse_money_cents(&reward_raw).filter(|&v| v > 0);
    let place_raw = extract_xml_tag_text(general_xml, "place");
    let hero_place = place_raw.trim().parse::<u32>().ok().filter(|&p| p > 0);
    let win_raw = extract_xml_tag_text(general_xml, "win");
    let hero_prize_cents = if !win_raw.is_empty() {
        parse_money_cents(&win_raw)
    } else {
        None
    };
    let start_raw = extract_xml_tag_text(general_xml, "startdate");
    let started_at_ts = {
        let ts = parse_timestamp_utc(&start_raw);
        (ts > 0).then_some(ts)
    };
    let multiplier_x100 = compute_spin_multiplier_x100(format, total_prize_pool_cents, buyin_cents);

    Some(ParsedTournamentSummary {
        room: Room::IPoker,
        tournament_hash: compute_tournament_hash(Room::IPoker, &tid),
        tournament_id: tid,
        title,
        format,
        buyin_cents,
        rake_cents: None,
        buyin_currency,
        players_count: None,
        total_prize_pool_cents,
        multiplier_x100,
        hero_name,
        hero_place,
        hero_prize_cents,
        started_at_ts,
    })
}

/// Extract winner prize summary from the final hand of a PokerStars Spin & Go (`<player> wins the tournament and receives $2.00 - congratulations!`).
pub fn parse_ps_winner_summary(
    raw_hand_text: &str,
    room: Room,
    tournament_id: &str,
    title: &str,
    buyin_cents: i32,
    buyin_currency: u8,
    format: GameFormat,
    hero_name: Option<&str>,
    timestamp_utc: i64,
) -> Option<ParsedTournamentSummary> {
    if !matches!(room, Room::PokerStars) || tournament_id.trim().is_empty() {
        return None;
    }
    const MARKER: &str = " wins the tournament and receives ";
    let mut prize_cents: Option<u64> = None;
    for l in raw_hand_text.lines().rev().take(28) {
        let line = l.trim();
        if let Some(pos) = line.find(MARKER) {
            let who = line[..pos].trim();
            let rest = &line[pos + MARKER.len()..];
            let amt_str = rest
                .split(" - congratulations")
                .next()
                .unwrap_or(rest)
                .trim()
                .trim_end_matches('!');
            if !who.is_empty() {
                if let Some(cents) = parse_money_cents(amt_str) {
                    prize_cents = Some(cents);
                    break;
                }
            }
        }
    }
    let prize = prize_cents?;
    let bi_u32 = (buyin_cents > 0).then_some(buyin_cents as u32);
    let total_prize_pool_cents = if format == GameFormat::BlastSpin {
        Some(prize)
    } else {
        None
    };
    let multiplier_x100 =
        compute_spin_multiplier_x100(Some(format), total_prize_pool_cents, bi_u32);
    // Never set `hero_place` or `hero_prize_cents` from a single final-hand winner line:
    // PokerStars Spin & Go HH files omit 3rd-place bust final hands and 2nd/3rd consolation
    // prizes, so partial final-hand records would skew ROI/ITM toward 100%. Full PokerStars
    // financials require external Tournament Summary files.
    Some(ParsedTournamentSummary {
        room,
        tournament_id: tournament_id.trim().to_string(),
        tournament_hash: compute_tournament_hash(room, tournament_id),
        title: title.to_string(),
        format: Some(format),
        buyin_cents: bi_u32,
        rake_cents: None,
        buyin_currency,
        players_count: (format == GameFormat::BlastSpin).then_some(3),
        total_prize_pool_cents,
        multiplier_x100,
        hero_name: hero_name.unwrap_or_default().to_string(),
        hero_place: None,
        hero_prize_cents: None,
        started_at_ts: (timestamp_utc > 0).then_some(timestamp_utc),
    })
}

fn map_pt4_site_to_room(site: &str) -> Option<Room> {
    let lo = site.trim().to_ascii_lowercase();
    if lo.is_empty() {
        return None;
    }
    if lo.contains("winning poker")
        || lo.contains("winningpoker")
        || lo == "wpn"
        || lo.contains("americas cardroom")
        || lo == "acr"
        || lo.contains("black chip")
        || lo.contains("yapoker")
    {
        Some(Room::Wpn)
    } else if lo.contains("pokerstars") {
        Some(Room::PokerStars)
    } else if lo.contains("pacific poker") || lo.contains("888") {
        Some(Room::Poker888)
    } else if lo.contains("ggnetwork")
        || lo.contains("ggpoker")
        || lo.contains("gg poker")
        || lo.contains("natural8")
        || lo.contains("pokerok")
    {
        Some(Room::GGPoker)
    } else if lo.contains("ipoker") {
        Some(Room::IPoker)
    } else if lo.contains("winamax") {
        Some(Room::Winamax)
    } else if lo.contains("partypoker") || lo.contains("party poker") || lo.contains("bwin") {
        Some(Room::PartyPoker)
    } else if lo.contains("chico")
        || lo.contains("betonline")
        || lo.contains("tigergaming")
        || lo.contains("sportsbetting")
    {
        Some(Room::Chico)
    } else if lo.contains("coinpoker") {
        Some(Room::CoinPoker)
    } else if lo.contains("wpt global") || lo.contains("wptglobal") {
        Some(Room::WptGlobal)
    } else if lo.contains("clubgg") {
        Some(Room::ClubGG)
    } else if lo.contains("pokerdom") {
        Some(Room::Pokerdom)
    } else if lo.contains("autopilot") {
        Some(Room::AutopilotPoker)
    } else {
        None
    }
}

/// Parse one [Open Tournament Summary](https://ts-specs.handhistory.org) object, with or without
/// the `"ots"` wrapper. The WPN client writes such files; PokerTracker 4 exports summaries as
/// `T#<id> - <buyin> - <date> - Summary.txt`, whatever is inside.
pub(crate) fn parse_ots_summary(
    doc: &serde_json::Map<String, serde_json::Value>,
) -> Option<ParsedTournamentSummary> {
    let ots = doc.get("ots").and_then(|v| v.as_object()).unwrap_or(doc);
    let text = |key: &str| ots.get(key).and_then(|v| v.as_str()).unwrap_or("").trim();
    let cents = |key: &str| {
        let value = ots.get(key)?;
        let amount: f64 = value
            .as_f64()
            .or_else(|| value.as_str()?.trim().parse().ok())?;
        (0.0..1e12)
            .contains(&amount)
            .then(|| (amount * 100.0).round() as u64)
    };
    let has_flag = |wanted: &[&str]| {
        ots.get("flags")
            .and_then(|v| v.as_array())
            .is_some_and(|flags| {
                flags
                    .iter()
                    .filter_map(|f| f.as_str())
                    .any(|f| wanted.iter().any(|w| f.eq_ignore_ascii_case(w)))
            })
    };

    let room = map_pt4_site_to_room(text("network_name"))
        .or_else(|| map_pt4_site_to_room(text("site_name")))?;
    // WPN writes `T#34478243` here and `Tournament #34478243` in the hands.
    let id = text("tournament_number");
    let tournament_id = id
        .strip_prefix("T#")
        .unwrap_or(id)
        .trim_start_matches('#')
        .to_owned();
    if tournament_id.is_empty() {
        return None;
    }

    // Play money and tickets have codes of their own (`XPM`, `TTS`): such amounts are not money.
    let money = detect_iso_currency(text("currency"));
    let fee = cents("fee_amount").unwrap_or(0);
    let bounty = cents("bounty_fee_amount").unwrap_or(0);
    let buyin_cents = money
        .and(cents("buyin_amount"))
        .and_then(|buyin| u32::try_from(buyin + fee + bounty).ok())
        .filter(|&total| total > 0);
    let total_prize_pool_cents = money.and(cents("prize_pool")).filter(|&pool| pool > 0);

    let title = text("tournament_name");
    let kind = text("type");
    let format = match detect_tournament_format_canonical(room, title, "", false, 0) {
        GameFormat::Mtt if has_flag(&["Lottery"]) => Some(GameFormat::BlastSpin),
        GameFormat::Mtt if has_flag(&["Satellite", "Steps"]) => Some(GameFormat::Satellite),
        GameFormat::Mtt if bounty > 0 || has_flag(&["Bounty", "Progressive-Bounty"]) => {
            Some(GameFormat::Pko)
        }
        GameFormat::Mtt if has_flag(&["Flipout"]) => Some(GameFormat::Flipout),
        GameFormat::Mtt if kind == "STT" || has_flag(&["SNG"]) => Some(GameFormat::Sng),
        // The WPN client writes no name, type or flags: the format stays unknown.
        GameFormat::Mtt if title.is_empty() && kind.is_empty() => None,
        by_title => Some(by_title),
    };
    let started_at = text("start_date_utc").replace('T', " ").replace('Z', " UTC");

    // WPN writes no `hero_player_name` and a zero prize for everyone, so leave hero_* empty.
    Some(ParsedTournamentSummary {
        room,
        tournament_hash: compute_tournament_hash(room, &tournament_id),
        tournament_id,
        title: title.to_owned(),
        format,
        buyin_cents,
        rake_cents: buyin_cents.map(|_| fee as u32),
        buyin_currency: match money {
            Some(currency) => currency as u8,
            None if text("currency").is_empty() => Currency::Chips as u8,
            None => Currency::Other as u8,
        },
        players_count: ots
            .get("player_count")
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n > 0),
        total_prize_pool_cents,
        multiplier_x100: compute_spin_multiplier_x100(format, total_prize_pool_cents, buyin_cents),
        hero_name: String::new(),
        hero_place: None,
        hero_prize_cents: None,
        started_at_ts: Some(parse_timestamp_utc(&started_at)).filter(|&ts| ts > 0),
    })
}

impl ParsedTournamentSummary {
    /// WPN summaries have no buy-in inside. The client and PokerTracker 4 write it in the file name
    /// only: `TS20260322 T34478243 E1 NL Hold'em $60.00 + $6.00.ots`,
    /// `T#34478243 - $60+$6 - 20262203 - Summary.txt`, or 3-part PKO `$25+$25+$5`.
    /// Take it from there if the name has the ID of this very tournament and the summary does not
    /// state another currency. `$0+$0` / `$0+$0+$0` proves nothing, so that buy-in stays unknown.
    pub fn with_buyin_from_file_name(mut self, path: &str) -> Self {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        // Entries of nested archives are called `inner.zip::name`.
        let name = name.rsplit("::").next().unwrap_or(name);
        let is_own_name = name.split(' ').any(|token| {
            token
                .strip_prefix('T')
                .is_some_and(|id| id.trim_start_matches('#') == self.tournament_id)
        });
        if self.buyin_cents.is_some() || !is_own_name {
            return self;
        }
        let money = name
            .find(['$', '€', '£', '¥', '￥'])
            .and_then(|start| {
                name[start..]
                    .split(|c: char| !(c.is_ascii_digit() || " .,+$€£¥￥".contains(c)))
                    .next()
            })
            .unwrap_or("");
        let parts: Vec<&str> = money.split('+').collect();
        if parts.len() != 2 && parts.len() != 3 {
            return self;
        }
        let cents = |part: &str| {
            parse_money_cents(part.trim_matches([' ', '.'])).and_then(|v| u32::try_from(v).ok())
        };
        let mut parsed = Vec::with_capacity(parts.len());
        for part in parts {
            let Some(c) = cents(part) else {
                return self;
            };
            parsed.push(c);
        }
        let total = parsed
            .iter()
            .try_fold(0u32, |acc, &c| acc.checked_add(c))
            .unwrap_or(0);
        let fee = *parsed.last().unwrap_or(&0);
        let has_non_fee = parsed[..parsed.len() - 1].iter().any(|&c| c > 0);
        if total > 0
            && has_non_fee
            && let Some(currency) = detect_symbol_currency(money).map(|c| c as u8)
            && [Currency::Chips as u8, currency].contains(&self.buyin_currency)
        {
            self.buyin_cents = Some(total);
            self.rake_cents = Some(fee);
            self.buyin_currency = currency;
        }
        self
    }
}

/// Parse a PokerTracker 4 exported Tournament Summary text block (`T#<id> - <buyin> - <date> - Summary.txt`).
pub fn parse_pt4_tournament_summary(text: &str) -> Option<ParsedTournamentSummary> {
    parse_pt4_summary_block(text)
}

pub(crate) fn parse_pt4_summary_block(text: &str) -> Option<ParsedTournamentSummary> {
    let trimmed = text.trim_start_matches('\u{FEFF}').trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut lines = trimmed.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    if !first.starts_with("PokerTracker 4 Tournament Summary")
        && !first.starts_with("PokerTracker Tournament Summary")
    {
        return None;
    }

    let mut room: Option<Room> = None;
    let mut tournament_id = String::new();
    let mut description = String::new();
    let mut table_type = String::new();
    let mut tourney_type = String::new();
    let mut buyin_raw: Option<String> = None;
    let mut fee_raw: Option<String> = None;
    let mut bounty_raw: Option<String> = None;
    let mut prize_pool_raw: Option<String> = None;
    let mut players_count: Option<u32> = None;
    let mut started_at_ts: Option<i64> = None;
    let mut has_place_bounty = false;

    for l in lines {
        let Some((k_raw, v_raw)) = l.split_once(':') else {
            continue;
        };
        let key = k_raw.trim().to_ascii_lowercase();
        let val = v_raw.trim();
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "site" => {
                room = map_pt4_site_to_room(val);
            }
            "tournament #" | "tournament id" | "tourney #" | "tourney id" => {
                let tid = val.trim_start_matches('#').trim();
                if !tid.is_empty() {
                    tournament_id = tid.to_string();
                }
            }
            "description" | "tournament name" | "tourney name" => {
                description = val.to_string();
            }
            "table type" => {
                table_type = val.to_string();
            }
            "tourney type" => {
                tourney_type = val.to_string();
            }
            "buyin" | "buy-in" | "buy in" => {
                buyin_raw = Some(val.to_string());
            }
            "fee" | "rake" => {
                fee_raw = Some(val.to_string());
            }
            "bounty" | "knockout" | "ko" => {
                bounty_raw = Some(val.to_string());
            }
            "prize pool" | "total prize pool" => {
                prize_pool_raw = Some(val.to_string());
            }
            "players" | "total players" => {
                if let Some(n) = val
                    .split_whitespace()
                    .next()
                    .and_then(|t| t.replace(',', "").parse::<u32>().ok())
                {
                    if n > 0 {
                        players_count = Some(n);
                    }
                }
            }
            "started" | "start date" => {
                let ts = parse_timestamp_utc(val);
                if ts > 0 {
                    started_at_ts = Some(ts);
                }
            }
            "place" => {
                let lo = l.to_ascii_lowercase();
                if let Some((_, rest)) = lo.split_once("bounty:") {
                    let amt = rest.split(',').next().unwrap_or(rest).trim();
                    let clean = normalize_currency_mojibake(amt);
                    if parse_money_cents(clean.as_ref()).is_some_and(|v| v > 0) {
                        has_place_bounty = true;
                    }
                }
            }
            _ => {}
        }
    }

    let room = room?;
    if tournament_id.is_empty() {
        return None;
    }

    let detect_cur = |s: &str| -> Option<Currency> {
        let clean = normalize_currency_mojibake(s);
        detect_symbol_currency(clean.as_ref()).or_else(|| detect_iso_currency(clean.as_ref()))
    };
    let detected_cur = buyin_raw
        .as_deref()
        .and_then(detect_cur)
        .or_else(|| fee_raw.as_deref().and_then(detect_cur))
        .or_else(|| bounty_raw.as_deref().and_then(detect_cur))
        .or_else(|| prize_pool_raw.as_deref().and_then(detect_cur))
        .unwrap_or(Currency::Usd);

    let parse_opt_money = |opt: Option<&str>| -> Option<u64> {
        let s = opt?;
        let clean = normalize_currency_mojibake(s);
        parse_money_cents(clean.as_ref())
    };
    let fee_part = parse_opt_money(fee_raw.as_deref());
    let bounty_part = parse_opt_money(bounty_raw.as_deref());
    let total_prize_pool_cents = parse_opt_money(prize_pool_raw.as_deref()).filter(|&v| v > 0);

    let combined = format!("{description} {table_type} {tourney_type}");
    let combined_lo = combined.to_ascii_lowercase();
    let is_freeroll = combined_lo.contains("freeroll");

    let (buyin_cents, rake_cents, buyin_currency, bounty_cents_for_fmt): (
        Option<u32>,
        Option<u32>,
        u8,
        i32,
    ) = if let Some(ref b_str) = buyin_raw {
        let clean_b = normalize_currency_mojibake(b_str);
        if clean_b.contains('+') {
            let pb = parse_tournament_buyin_with_context(clean_b.as_ref(), detected_cur, false);
            let cur = if pb.currency != Currency::Chips {
                pb.currency
            } else {
                detected_cur
            };
            let b_cents = pb.bounty_pool_cents.max(bounty_part.unwrap_or(0) as i32);
            if pb.known && pb.buyin_cents > 0 {
                (
                    Some(pb.buyin_cents as u32),
                    fee_part.map(|v| v as u32),
                    cur as u8,
                    b_cents,
                )
            } else if is_freeroll {
                (Some(0), Some(0), cur as u8, b_cents)
            } else {
                (None, None, cur as u8, b_cents)
            }
        } else {
            let b_part = parse_money_cents(clean_b.as_ref());
            let total = b_part
                .unwrap_or(0)
                .saturating_add(fee_part.unwrap_or(0))
                .saturating_add(bounty_part.unwrap_or(0));
            let b_cents = bounty_part.unwrap_or(0).min(i32::MAX as u64) as i32;
            if total > 0 {
                (
                    u32::try_from(total).ok(),
                    fee_part.and_then(|v| u32::try_from(v).ok()),
                    detected_cur as u8,
                    b_cents,
                )
            } else if is_freeroll {
                (Some(0), Some(0), detected_cur as u8, b_cents)
            } else {
                (None, None, detected_cur as u8, b_cents)
            }
        }
    } else {
        let total = fee_part
            .unwrap_or(0)
            .saturating_add(bounty_part.unwrap_or(0));
        let b_cents = bounty_part.unwrap_or(0).min(i32::MAX as u64) as i32;
        if total > 0 {
            (
                u32::try_from(total).ok(),
                fee_part.and_then(|v| u32::try_from(v).ok()),
                detected_cur as u8,
                b_cents,
            )
        } else {
            (None, None, detected_cur as u8, b_cents)
        }
    };

    let format = Some(
        if combined_lo.contains("lottery")
            || combined_lo.contains("spin")
            || combined_lo.contains("jackpot")
            || combined_lo.contains("blast")
            || combined_lo.contains("expresso")
            || combined_lo.contains("twister")
            || combined_lo.contains("windfall")
        {
            GameFormat::BlastSpin
        } else if combined_lo.contains("mystery") {
            GameFormat::MysteryBounty
        } else if has_satellite_marker(&combined_lo, &combined) || has_word_ci(&combined_lo, "sat")
        {
            GameFormat::Satellite
        } else if bounty_cents_for_fmt > 0
            || has_place_bounty
            || combined_lo.contains("bounty")
            || combined_lo.contains("pko")
            || combined_lo.contains("knockout")
            || combined_lo.contains("knock-out")
            || has_ko_word(&combined_lo)
        {
            GameFormat::Pko
        } else if combined_lo.contains("flipout")
            || combined_lo.contains("flip & go")
            || combined_lo.contains("flip&go")
        {
            GameFormat::Flipout
        } else if (has_word_ci(&combined_lo, "stt")
            || has_word_ci(&combined_lo, "sng")
            || combined_lo.contains("sit & go")
            || combined_lo.contains("sit&go"))
            && !has_word_ci(&combined_lo, "mtt")
        {
            GameFormat::Sng
        } else if has_word_ci(&combined_lo, "mtt") {
            GameFormat::Mtt
        } else {
            detect_tournament_format_canonical(room, &combined, "", false, bounty_cents_for_fmt)
        },
    );

    let multiplier_x100 = compute_spin_multiplier_x100(format, total_prize_pool_cents, buyin_cents);
    // PT4 Tournament Summary does not mark which `Place:` row belongs to Hero, so leave hero_* empty.
    Some(ParsedTournamentSummary {
        room,
        tournament_hash: compute_tournament_hash(room, &tournament_id),
        tournament_id,
        title: description,
        format,
        buyin_cents,
        rake_cents,
        buyin_currency,
        players_count,
        total_prize_pool_cents,
        multiplier_x100,
        hero_name: String::new(),
        hero_place: None,
        hero_prize_cents: None,
        started_at_ts,
    })
}
