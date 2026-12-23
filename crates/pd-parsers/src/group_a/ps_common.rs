//! Shared parsing helpers for PokerStars-derived hand histories (PokerStars, Zoom, ClawPoker,
//! GGPoker PokerCraft/H2N4/H2N3, and CoinPoker native/H2N4/H2N3).

use chrono::{NaiveDate, NaiveTime};
use pd_model::pot_layers::{
    check_joint_payout_feasibility_with_showdown, compute_exact_pot_layers, eval_nlh_7,
    DeclaredPotBreakdown, ExactPotLayer, NlhShowdownContext,
};
pub use pd_model::pot_layers::{
    is_recovered_coinpoker_negative_rake, is_summary_monetary_line, parse_summary_pot_line_strict,
    SummaryPotLine,
};
use pd_model::{
    parse_units, ActionKind, BoardSet, Card, Currency, GameFormat, GameType, HoleCards,
    QuarantineReason, RawEvent, RawSeat, Street, Units, UNIT_SCALE,
};

/// Zero-allocation ASCII case-insensitive substring byte offset (`needle_lower` must be lowercase ASCII).
#[inline]
pub fn find_ascii_ci_pos(haystack: &str, needle_lower: &[u8]) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nl = needle_lower.len();
    if nl == 0 || hb.len() < nl {
        return None;
    }
    let first = needle_lower[0];
    let mut i = 0;
    let limit = hb.len() - nl;
    while i <= limit {
        if hb[i].to_ascii_lowercase() == first {
            let mut ok = true;
            let mut j = 1;
            while j < nl {
                if hb[i + j].to_ascii_lowercase() != needle_lower[j] {
                    ok = false;
                    break;
                }
                j += 1;
            }
            if ok {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Zero-allocation ASCII case-insensitive substring match (`needle_lower` must be lowercase ASCII).
#[inline]
pub fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    find_ascii_ci_pos(haystack, needle_lower).is_some()
}

/// Parse a timestamp `"YYYY/MM/DD H:MM:SS"` (or `"YYYY-MM-DD HH:MM:SS"`) with an optional timezone
/// token (`UTC`, `GMT`, `ET`, `EDT`, `EST`, `MSK`, `CET`, `CEST`, `WET`, `BRT`, `+03`, `-05:00`, etc.)
/// into UTC epoch seconds.
pub fn parse_ymd_hms_tz(date_str: &str, tz_opt: Option<&str>) -> i64 {
    let mut parts = date_str.split_whitespace();
    let Some(d_part) = parts.next() else {
        return 0;
    };
    let Some(t_part) = parts.next() else {
        return 0;
    };
    let d_sep = if d_part.contains('/') { '/' } else { '-' };
    let mut di = d_part.split(d_sep);
    let (Some(ys), Some(ms), Some(ds)) = (di.next(), di.next(), di.next()) else {
        return 0;
    };
    let mut ti = t_part.split(':');
    let (Some(hs), Some(mis), Some(ss)) = (ti.next(), ti.next(), ti.next()) else {
        return 0;
    };
    let (Ok(y), Ok(m), Ok(d), Ok(h), Ok(mi), Ok(s)) = (
        ys.parse::<i32>(),
        ms.parse::<u32>(),
        ds.parse::<u32>(),
        hs.parse::<u32>(),
        mis.parse::<u32>(),
        ss.parse::<u32>(),
    ) else {
        return 0;
    };
    let Some(date) = NaiveDate::from_ymd_opt(y, m, d) else {
        return 0;
    };
    let Some(time) = NaiveTime::from_hms_opt(h, mi, s) else {
        return 0;
    };
    let naive_epoch = date.and_time(time).and_utc().timestamp();
    let offset_secs = tz_opt
        .and_then(|tz| parse_tz_offset_secs_at(tz, y, m, d, h))
        .unwrap_or(0);
    naive_epoch - offset_secs
}

#[inline]
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[inline]
fn weekday_sunday0(y: i32, m: u32, d: u32) -> u32 {
    (days_from_civil(y, m, d) + 4).rem_euclid(7) as u32
}

#[inline]
pub(crate) fn us_eastern_offset_secs(year: i32, month: u32, day: u32, hour: u32) -> i64 {
    // US Energy Policy Act of 2005 (2007+): 2nd Sunday of March 02:00 -> 1st Sunday of November 02:00.
    // Pre-2007 (1987..=2006): 1st Sunday of April 02:00 -> last Sunday of October 02:00.
    let (dst_start_month, dst_start_day, dst_end_month, dst_end_day) = if year >= 2007 {
        let dow_mar1 = weekday_sunday0(year, 3, 1);
        let start_day = 8 + (7 - dow_mar1) % 7;
        let dow_nov1 = weekday_sunday0(year, 11, 1);
        let end_day = 1 + (7 - dow_nov1) % 7;
        (3u32, start_day, 11u32, end_day)
    } else {
        let dow_apr1 = weekday_sunday0(year, 4, 1);
        let start_day = 1 + (7 - dow_apr1) % 7;
        let dow_oct31 = weekday_sunday0(year, 10, 31);
        let end_day = 31 - dow_oct31;
        (4u32, start_day, 10u32, end_day)
    };

    let cur = (month, day, hour);
    let in_dst = cur >= (dst_start_month, dst_start_day, 2) && cur < (dst_end_month, dst_end_day, 2);
    if in_dst {
        -4 * 3600
    } else {
        -5 * 3600
    }
}

/// Parse timezone abbreviation or numeric offset (`+03`, `-04:00`, `MSK`, `ET`, `UTC`, ...)
/// into seconds east of UTC at a local civil timestamp `(year, month, day, hour)`.
pub fn parse_tz_offset_secs_at(
    tz: &str,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
) -> Option<i64> {
    let t = tz.trim().trim_end_matches(']');
    if t == "ET" {
        return Some(us_eastern_offset_secs(year, month, day, hour));
    }
    parse_tz_offset_secs(t)
}

/// Parse `"DD MM YYYY HH:MM:SS"` (888poker format) into UTC epoch seconds.
pub fn parse_dmy_hms_utc(s: &str) -> i64 {
    let toks: Vec<&str> = s.split_whitespace().collect();
    if toks.len() < 4 {
        return 0;
    }
    let (Ok(d), Ok(m), Ok(y)) = (
        toks[0].parse::<u32>(),
        toks[1].parse::<u32>(),
        toks[2].parse::<i32>(),
    ) else {
        return 0;
    };
    let mut ti = toks[3].split(':');
    let (Some(hs), Some(mis), Some(ss)) = (ti.next(), ti.next(), ti.next()) else {
        return 0;
    };
    let (Ok(h), Ok(mi), Ok(sec)) = (hs.parse::<u32>(), mis.parse::<u32>(), ss.parse::<u32>()) else {
        return 0;
    };
    NaiveDate::from_ymd_opt(y, m, d)
        .and_then(|dt| dt.and_hms_opt(h, mi, sec))
        .map(|ndt| ndt.and_utc().timestamp())
        .unwrap_or(0)
}

/// Parse timezone abbreviation or numeric offset (`+03`, `-04:00`, `MSK`, `ET`, `UTC`, ...) into seconds east of UTC.
pub fn parse_tz_offset_secs(tz: &str) -> Option<i64> {
    let t = tz.trim().trim_end_matches(']');
    match t {
        "UTC" | "GMT" | "WET" | "Z" => Some(0),
        "MSK" | "TRT" => Some(3 * 3600),
        "CET" | "WEST" | "BST" => Some(3600),
        "CEST" | "EET" => Some(2 * 3600),
        "EEST" => Some(3 * 3600),
        "ET" | "EDT" | "AST" => Some(-4 * 3600),
        "EST" | "CDT" => Some(-5 * 3600),
        "CST" | "MDT" => Some(-6 * 3600),
        "MST" | "PDT" => Some(-7 * 3600),
        "PST" => Some(-8 * 3600),
        "BRT" | "ART" => Some(-3 * 3600),
        _ => {
            let bytes = t.as_bytes();
            if bytes.len() >= 2 && (bytes[0] == b'+' || bytes[0] == b'-') {
                let sign = if bytes[0] == b'-' { -1i64 } else { 1i64 };
                let rest = &t[1..];
                if let Some((hh, mm)) = rest.split_once(':') {
                    let h = hh.parse::<i64>().ok()?;
                    let m = mm.parse::<i64>().ok()?;
                    if !(0..=14).contains(&h) || !(0..=59).contains(&m) {
                        return None;
                    }
                    return Some(sign * (h * 3600 + m * 60));
                }
                if rest.len() == 4 && rest.is_ascii() {
                    let h = rest[..2].parse::<i64>().ok()?;
                    let m = rest[2..].parse::<i64>().ok()?;
                    if !(0..=14).contains(&h) || !(0..=59).contains(&m) {
                        return None;
                    }
                    return Some(sign * (h * 3600 + m * 60));
                }
                let h = rest.parse::<i64>().ok()?;
                if !(0..=14).contains(&h) {
                    return None;
                }
                return Some(sign * h * 3600);
            }
            None
        }
    }
}

/// True when `"YYYY/MM/DD H:MM:SS"` (Eastern wall time) falls in the hour 01:xx that occurs twice
/// on the day US daylight saving time ends.
fn is_et_fallback_hour(et_time: &str) -> bool {
    let mut parts = et_time.split_whitespace();
    let (Some(d_part), Some(t_part)) = (parts.next(), parts.next()) else {
        return false;
    };
    let mut di = d_part.split(|c| c == '/' || c == '-');
    let (Some(Ok(y)), Some(Ok(m)), Some(Ok(d))) = (
        di.next().map(str::parse::<i32>),
        di.next().map(str::parse::<u32>),
        di.next().map(str::parse::<u32>),
    ) else {
        return false;
    };
    t_part.split(':').next().and_then(|h| h.parse::<u32>().ok()) == Some(1)
        && us_eastern_offset_secs(y, m, d, 1) == -4 * 3600
        && us_eastern_offset_secs(y, m, d, 2) == -5 * 3600
}

/// Find the first `YYYY/MM/DD H:MM:SS [TZ]` occurrence inside a header line and convert to UTC epoch seconds.
pub fn extract_header_timestamp(line: &str) -> i64 {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i + 17 <= bytes.len() {
        if bytes[i].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit()
            && (bytes[i + 4] == b'/' || bytes[i + 4] == b'-')
            && bytes[i + 5].is_ascii_digit()
            && bytes[i + 6].is_ascii_digit()
            && (bytes[i + 7] == b'/' || bytes[i + 7] == b'-')
            && bytes[i + 8].is_ascii_digit()
            && bytes[i + 9].is_ascii_digit()
            && bytes[i + 10] == b' '
        {
            let tail = &line[i..];
            let mut toks = tail.split_whitespace();
            let d = toks.next().unwrap_or("");
            let t = toks.next().unwrap_or("");
            let tz = toks.next().filter(|tok| !tok.starts_with('['));
            // PokerStars writes a literal `CET` all year and adds the DST-aware Eastern time in
            // brackets (`... CET [... ET]`); prefer the bracketed ET over the fixed-offset label.
            let et_time = tz.and_then(|_| {
                let (bd, bt, btz) = (toks.next()?, toks.next()?, toks.next()?);
                let bd = bd.strip_prefix('[')?;
                (btz.trim_end_matches(']') == "ET").then(|| format!("{bd} {bt}"))
            });
            let bracket_ts = et_time
                .as_deref()
                .map_or(0, |et| parse_ymd_hms_tz(et, Some("ET")));
            let date_time = format!("{d} {t}");
            let ts = if bracket_ts > 0 {
                // On US fall-back day 01:xx ET repeats (EDT then EST); match against labelled local time.
                let label_ts = parse_ymd_hms_tz(&date_time, tz);
                match et_time {
                    Some(et)
                        if label_ts > 0
                            && tz.and_then(parse_tz_offset_secs).is_some()
                            && is_et_fallback_hour(&et) =>
                    {
                        let (edt_ts, est_ts) = (bracket_ts, bracket_ts + 3600);
                        if (label_ts - est_ts).abs() < (label_ts - edt_ts).abs() {
                            est_ts
                        } else {
                            edt_ts
                        }
                    }
                    _ => bracket_ts,
                }
            } else {
                parse_ymd_hms_tz(&date_time, tz)
            };
            if ts > 0 {
                return ts;
            }
        }
        i += 1;
    }
    0
}

/// Parse Roman numeral or decimal tournament level string (e.g. `"I"` -> 1, `"XIV"` -> 14, `"22"` -> 22).
pub fn parse_level(raw: &str) -> i16 {
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    if let Ok(v) = s.parse::<i16>() {
        return v;
    }
    let mut total: i32 = 0;
    let mut prev: i32 = 0;
    for b in s.bytes().rev() {
        let val = match b.to_ascii_uppercase() {
            b'I' => 1,
            b'V' => 5,
            b'X' => 10,
            b'L' => 50,
            b'C' => 100,
            b'D' => 500,
            b'M' => 1000,
            _ => return 0,
        };
        if val < prev {
            total = total.saturating_sub(val);
        } else {
            total = total.saturating_add(val);
        }
        prev = val;
    }
    total.clamp(0, i16::MAX as i32) as i16
}

/// A tournament title can contain both "Level" and ratios like "(1/2)".
/// Prefer the final level clause when it contains the stakes.
pub(super) fn level_and_stakes(header: &str) -> (i16, &str) {
    let Some(pos) = header.rfind("Level") else {
        return (0, header);
    };
    let tail = &header[pos + "Level".len()..];
    let token = tail
        .trim_start()
        .split(|c: char| c.is_whitespace() || c == '(')
        .next()
        .unwrap_or("");
    let stakes = if tail.contains('(') { &header[pos..] } else { header };
    (parse_level(token), stakes)
}

/// Detect `Currency` from a stakes or buy-in string.
pub fn detect_currency(s: &str, is_tournament: bool) -> Currency {
    if is_tournament {
        return Currency::Chips;
    }
    if s.contains("JPY") {
        return Currency::Other;
    }
    if s.contains('₮') || s.contains("CPCC") || s.contains("USDT") {
        Currency::Usdt
    } else if s.contains('€') || s.contains("EUR") {
        Currency::Eur
    } else if s.contains('£') || s.contains("GBP") {
        Currency::Gbp
    } else if s.contains('¥') || s.contains("CNY") {
        Currency::Cny
    } else if s.contains("CAD") {
        Currency::Cad
    } else if s.contains("BRL") || s.contains("R$") {
        Currency::Brl
    } else if s.contains('₽') || s.contains("RUB") {
        Currency::Rub
    } else if s.contains('$') || s.contains("USD") {
        Currency::Usd
    } else {
        Currency::Chips
    }
}

/// Detect PokerStars-style unsupported split/limit/draw/stud variants from header remainder.
pub(crate) fn detect_unsupported_ps_variant(rest: &str) -> Option<&'static str> {
    let before_ts = rest
        .find(" - 20")
        .or_else(|| rest.find(" - 19"))
        .map_or(rest, |i| &rest[..i]);
    let lo = before_ts
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    for (needle, label) in [
        ("2-7 triple draw", "2-7 Triple Draw"),
        ("triple draw", "Triple Draw"),
        ("2-7 single draw", "2-7 Single Draw"),
        ("single draw", "Single Draw"),
        ("5-card draw", "5-Card Draw"),
        ("5 card draw", "5 Card Draw"),
        ("five card draw", "Five Card Draw"),
        ("badugi", "Badugi"),
        ("7 card stud hi/lo", "7 Card Stud Hi/Lo"),
        ("7 card stud", "7 Card Stud"),
        ("7-card stud", "7-Card Stud"),
        ("seven card stud", "Seven Card Stud"),
        ("stud hi/lo", "Stud Hi/Lo"),
        ("stud h/l", "Stud H/L"),
        ("razz", "Razz"),
        ("courchevel", "Courchevel"),
        ("omaha hi/lo", "Omaha Hi/Lo"),
        ("omaha hi-lo", "Omaha Hi/Lo"),
        ("omaha h/l", "Omaha H/L"),
        ("8-game", "8-Game"),
        ("fixed limit", "Fixed Limit"),
    ] {
        if lo.contains(needle) {
            return Some(label);
        }
    }
    if lo.contains("horse (") || lo.starts_with("horse ") || lo.contains(" horse -") {
        return Some("HORSE");
    }
    for (pat, label) in [
        ("hold'em limit", "Limit Hold'em"),
        ("holdem limit", "Limit Hold'em"),
        ("limit hold'em", "Limit Hold'em"),
        ("limit holdem", "Limit Hold'em"),
    ] {
        let mut scan_from = 0usize;
        while let Some(rel) = lo[scan_from..].find(pat) {
            let pos = scan_from + rel;
            let prefix = lo[..pos].trim_end();
            let preceded_by_no_or_pot = prefix.ends_with("no")
                || prefix.ends_with("pot")
                || prefix.ends_with("no-")
                || prefix.ends_with("pot-");
            if !preceded_by_no_or_pot {
                return Some(label);
            }
            scan_from = pos + pat.len();
        }
    }
    None
}

/// True when `plo` stands as its own token (`PLO`, `PLO4`, `Sunday PLO`), not inside a longer
/// word such as `Explosion` or `Deploy` in a tournament title. `lower` must be lowercase ASCII.
pub(crate) fn contains_plo_word(lower: &str) -> bool {
    let b = lower.as_bytes();
    lower.match_indices("plo").any(|(i, _)| {
        let before = i == 0 || !b[i - 1].is_ascii_alphabetic();
        let after = i + 3 >= b.len() || !b[i + 3].is_ascii_alphabetic();
        before && after
    })
}

/// Detect `GameType` from header text.
pub fn detect_game_type(header: &str) -> GameType {
    let lower = header.to_ascii_lowercase();
    if lower.contains("plo6")
        || lower.contains("plo 6")
        || lower.contains("6 card omaha")
        || lower.contains("6-card omaha")
    {
        GameType::Plo6
    } else if lower.contains("plo5")
        || lower.contains("plo 5")
        || lower.contains("5 card omaha")
        || lower.contains("5-card omaha")
    {
        GameType::Plo5
    } else if lower.contains("omaha") || contains_plo_word(&lower) {
        GameType::Plo4
    } else if lower.contains("6+ hold") || lower.contains("short deck") || lower.contains("shortdeck")
    {
        GameType::ShortDeck
    } else {
        GameType::Nlh
    }
}

/// Parse buy-in and optional PKO bounty component (in cents) from a tournament header slice.
/// Delegates to canonical [`crate::tournament_meta::parse_tournament_buyin`].
pub fn parse_buyin_cents(text: &str) -> (i32, i32) {
    let pb = crate::tournament_meta::parse_tournament_buyin(text);
    (pb.buyin_cents, pb.bounty_pool_cents)
}

/// Detect tournament sub-format (PKO, Mystery Bounty, Satellite, Flipout, Battle Royale, Spin&Gold, SNG, MTT).
/// Delegates to canonical [`crate::tournament_meta::detect_tournament_format_canonical`].
pub fn detect_tournament_format(title: &str, has_seat_bounty: bool, bounty_pool_cents: i32) -> GameFormat {
    crate::tournament_meta::detect_tournament_format_canonical(
        pd_model::Room::Unknown,
        title,
        "",
        has_seat_bounty,
        bounty_pool_cents,
    )
}

/// Skip export padding without trimming any spaces from player names.
pub(super) fn hand_lines(raw_hand: &str) -> impl Iterator<Item = &str> {
    raw_hand.lines().filter(|line| !line.trim_start().is_empty())
}

/// Split on the final quote: the table name itself can contain apostrophes,
/// seat numbers or tournament size labels.
pub(crate) fn split_quoted_table(line: &str) -> Option<(&str, &str)> {
    line.strip_prefix("Table '")
        .or_else(|| line.strip_prefix("Table: '"))?
        .rsplit_once('\'')
}

/// Parse a PokerStars/GG/CoinPoker table line:
/// `Table '<name>' <N>-max Seat #<btn> is the button`
/// Returns `(table_name, table_max, button_seat)`.
pub fn parse_ps_table_line(line: &str) -> Option<(String, u8, u8)> {
    let (table_name, after) = split_quoted_table(line)?;
    let table_max = extract_max_seats(after).unwrap_or(9);
    let button_seat = extract_button_seat(after).unwrap_or(0);
    Some((table_name.to_owned(), table_max, button_seat))
}

pub fn extract_max_seats(s: &str) -> Option<u8> {
    if let Some(idx) = s.find("-max") {
        let prefix = &s[..idx];
        let num_str = prefix.rsplit(|c: char| !c.is_ascii_digit()).next()?;
        return num_str.parse::<u8>().ok();
    }
    if let Some(idx) = s.find(" Max") {
        let prefix = s[..idx].trim_end();
        let num_str = prefix.rsplit(|c: char| !c.is_ascii_digit()).next()?;
        return num_str.parse::<u8>().ok();
    }
    None
}

pub fn extract_button_seat(s: &str) -> Option<u8> {
    if let Some(idx) = s.find("Seat #") {
        let after = &s[idx + 6..];
        let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        return num_str.parse::<u8>().ok();
    }
    if let Some(idx) = s.find("Seat ") {
        let after = &s[idx + 5..];
        if after.contains("is the button") {
            let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            return num_str.parse::<u8>().ok();
        }
    }
    None
}

/// Inspect the same header area and both table spellings as the converted-room parsers.
pub fn extract_table_name_fast(raw_hand: &str) -> Option<&str> {
    raw_hand.lines().skip(1).take(4).find_map(|line| {
        split_quoted_table(line.trim_start()).map(|(name, _)| name)
    })
}

/// Parse a PokerStars/GG/CoinPoker seat line, preserving leading/trailing spaces and parentheses in nicknames:
/// `Seat 3:  LeadSpace1 (10,000 in chips, $4.90 bounty) is sitting out`
pub fn parse_ps_seat_line(line: &str) -> Option<RawSeat> {
    let (seat_no, after_colon) = split_seat_label(line)?;

    // Find the LAST " in chips" (or Spanish " en fichas") occurrence and walk back to its opening " ("
    let (in_chips_pos, marker_len) = after_colon
        .rfind(" in chips")
        .map(|p| (p, " in chips".len()))
        .or_else(|| {
            after_colon
                .rfind(" en fichas")
                .map(|p| (p, " en fichas".len()))
        })?;
    let paren_open = after_colon[..in_chips_pos].rfind(" (")?;
    // Exact player name (DO NOT trim — PokerStars allows leading/trailing spaces like " LeadSpace1"!)
    let player_name = after_colon[..paren_open].to_owned();
    if player_name.is_empty() {
        return None;
    }

    let stack_str = &after_colon[paren_open + 2..in_chips_pos];
    let starting_stack = parse_units(stack_str)?;

    let after_chips = &after_colon[in_chips_pos + marker_len..];
    let mut bounty: Units = 0;
    if let Some(close_paren) = after_chips.find(')') {
        let inside = &after_chips[..close_paren];
        if let Some(comma) = inside.find(',') {
            let raw_b = inside[comma + 1..].trim();
            let b_end = find_ascii_ci_pos(raw_b, b"bounty")
                .or_else(|| find_ascii_ci_pos(raw_b, b"recompensa"));
            if let Some(pos) = b_end {
                let amount_slice = raw_b[..pos].trim();
                if let Some(bu) = parse_units(amount_slice) {
                    bounty = bu;
                }
            }
        }
    }
    let tail = after_chips;
    let is_sitting_out = tail.contains("is sitting out") || tail.contains("out of hand");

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

/// Extract all valid cards from bracketed groups like `"[Jh 9h 6s] [9c]"` or `"[ 3h 2d 7s 7d 8c ]"`.
pub fn parse_bracket_cards(s: &str) -> Vec<Card> {
    let mut cards = Vec::with_capacity(5);
    let mut rem = s;
    while let Some(open) = rem.find('[') {
        let after_open = &rem[open + 1..];
        let Some(close) = after_open.find(']') else {
            break;
        };
        let inside = &after_open[..close];
        for tok in inside.split(|c: char| c.is_whitespace() || c == ',') {
            if !tok.is_empty() {
                if let Some(c) = Card::parse(tok) {
                    cards.push(c);
                }
            }
        }
        rem = &after_open[close + 1..];
    }
    cards
}

/// Consume exactly one separator, preserving any leading space in the nickname.
pub(super) fn split_seat_label(line: &str) -> Option<(u8, &str)> {
    let (seat, rest) = line.strip_prefix("Seat ")?.split_once(':')?;
    Some((seat.trim().parse().ok()?, rest.strip_prefix(char::is_whitespace)?))
}

fn split_actor<'a>(line: &'a str, seats: &[RawSeat], colon: bool) -> Option<(usize, &'a str)> {
    let mut best: Option<(usize, &str)> = None;
    for (idx, s) in seats.iter().enumerate() {
        let name = s.player_name.as_str();
        let Some(mut rest) = line.strip_prefix(name) else { continue };
        if colon {
            let Some(tail) = rest.strip_prefix(':') else { continue };
            rest = tail;
        }
        if let Some(action) = rest.strip_prefix(char::is_whitespace)
            && best.is_none_or(|(i, _)| name.len() > seats[i].player_name.len())
        {
            best = Some((idx, action));
        }
    }
    best
}

/// Match the longest seated nickname before a colon and a whitespace separator.
pub fn split_actor_colon<'a>(line: &'a str, seats: &[RawSeat]) -> Option<(usize, &'a str)> {
    split_actor(line, seats, true)
}

/// Match a colon-separated action line (`"{name}: {action}"`), deferring when a longer
/// seated nickname containing a colon is followed by a Group-A collect or cashout clause
/// (e.g. player `"P1: Bob"` when seat `"P1"` also exists, `R15-P1-02`).
pub fn split_actor_colon_action<'a>(line: &'a str, seats: &[RawSeat]) -> Option<(usize, &'a str)> {
    let (idx, act) = split_actor_colon(line, seats)?;
    if let Some((col_idx, _)) = split_actor_space_if(line, seats, is_group_a_collect_or_cashout_tail)
    {
        if seats[col_idx].player_name.len() > seats[idx].player_name.len() {
            return None;
        }
    }
    Some((idx, act))
}

/// Match a known seated player name followed by whitespace whose remaining tail satisfies `pred`,
/// selecting the longest matching seated nickname (`R14-P1-03`).
pub fn split_actor_space_if<'a, F>(
    line: &'a str,
    seats: &[RawSeat],
    mut pred: F,
) -> Option<(usize, &'a str)>
where
    F: FnMut(&str) -> bool,
{
    let mut best: Option<(usize, &str)> = None;
    for (idx, s) in seats.iter().enumerate() {
        let name = s.player_name.as_str();
        let Some(rest) = line.strip_prefix(name) else { continue };
        if let Some(action) = rest.strip_prefix(char::is_whitespace) {
            let action_trim = action.trim_start();
            if pred(action_trim)
                && best.is_none_or(|(i, _)| name.len() > seats[i].player_name.len())
            {
                best = Some((idx, action_trim));
            }
        }
    }
    best
}

#[inline]
pub fn is_group_a_collect_or_cashout_tail(tail: &str) -> bool {
    strip_action_keyword_ws(tail, "collected").is_some()
        || tail.starts_with("Receives Cashout (")
        || tail.starts_with("Pays Cashout Risk (")
        || match_executed_cashout_verb_prefix(tail).is_some()
        || match_direct_cashout_noun_prefix(tail).is_some()
}

/// Match a known seated player name followed by a space (e.g. `"{name} collected ..."` or `"{name} cashed out ..."`).
pub fn split_actor_space<'a>(line: &'a str, seats: &[RawSeat]) -> Option<(usize, &'a str)> {
    split_actor(line, seats, false).map(|(idx, action)| (idx, action.trim_start()))
}

/// Find seat index by exact player name (falling back to trimmed comparison only if no exact match exists).
pub fn find_seat_by_name(seats: &[RawSeat], name: &str) -> Option<usize> {
    seats
        .iter()
        .position(|s| s.player_name == name)
        .or_else(|| {
            let t = name.trim();
            seats.iter().position(|s| s.player_name.trim() == t)
        })
}

/// Parse the first decimal/currency amount from the start of a token slice (e.g. `"₮24.62 | ..."` -> `246_200`).
pub fn parse_leading_units(s: &str) -> Option<Units> {
    take_amount(&mut s.split_whitespace())
}

pub fn consume_leading_units(s: &str) -> Option<(Units, &str)> {
    fn next_ws_span(src: &str, mut start: usize) -> Option<(usize, usize)> {
        while start < src.len() {
            let ch = src[start..].chars().next()?;
            if !ch.is_whitespace() {
                break;
            }
            start += ch.len_utf8();
        }
        if start >= src.len() {
            return None;
        }
        let mut end = start;
        while end < src.len() {
            let ch = src[end..].chars().next()?;
            if ch.is_whitespace() {
                break;
            }
            end += ch.len_utf8();
        }
        Some((start, end))
    }

    let delimiters = ['(', ')', ',', '|', ']'];
    let (s1, e1) = next_ws_span(s, 0)?;
    let first = s[s1..e1].trim_matches(delimiters);
    let (amount, end_pos) = match first {
        "$" | "€" | "£" | "₽" | "¥" | "₮" | "US$" | "CA$" | "AU$" | "NZ$" | "C$" | "R$" => {
            let (s2, e2) = next_ws_span(s, e1)?;
            (s[s2..e2].trim_matches(delimiters), e2)
        }
        _ => (first, e1),
    };
    let cleaned = amount.trim_end_matches(|c: char| {
        matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '|')
    });
    let units = parse_units(cleaned)?;
    Some((units, s[end_pos..].trim_start()))
}

fn take_amount(words: &mut std::str::SplitWhitespace<'_>) -> Option<Units> {
    let delimiters = ['(', ')', ',', '|', ']'];
    let first = words.next()?.trim_matches(delimiters);
    // Currency and amount can be separated by a space, including NBSP.
    let amount = match first {
        "$" | "€" | "£" | "₽" | "¥" | "₮" | "US$" | "CA$" | "AU$" | "NZ$" | "C$" | "R$" => {
            words.next()?.trim_matches(delimiters)
        }
        _ => first,
    };
    let cleaned = amount.trim_end_matches(|c: char| {
        matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '|')
    });
    parse_units(cleaned)
}

/// Parse stakes `(sb/bb[/ante])` or `(sb/bb(ante))` or `(sb/bb ante X ...)` from inside parentheses.
/// Returns `(sb, bb, ante)`.
pub fn parse_stakes_parens(inside: &str) -> Option<(Units, Units, Units)> {
    // Handle GG nested ante format: "1,500/3,000(350)"
    let mut ante_units: Units = 0;
    let main_part = if let Some(open) = inside.find('(') {
        if let Some(close) = inside[open + 1..].find(')') {
            let a_str = &inside[open + 1..open + 1 + close];
            if let Some(a) = parse_units(a_str) {
                ante_units = a;
            }
        }
        &inside[..open]
    } else {
        inside
    };

    // Strip trailing currency code / "ante X" / "- Ante X"
    let lower = main_part.to_ascii_lowercase();
    let blinds_part = if let Some(ai) = lower.find("ante") {
        let after_ante = main_part[ai + 4..].trim();
        if let Some(a) = parse_leading_units(after_ante) {
            ante_units = a;
        }
        main_part[..ai].trim().trim_end_matches('-').trim()
    } else {
        main_part.trim()
    };

    // Whitespace around a slash is optional. Only the final amount can
    // carry currency/cap markers; reject title ratios such as `(1/2 stack)`.
    let stake = |s: &str| {
        let mut words = s.split_whitespace();
        let amount = take_amount(&mut words)?;
        words.next().is_none().then_some(amount)
    };
    let mut parts = blinds_part.split('/');
    let sb = stake(parts.next()?)?;
    let second = parts.next()?;
    let third = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let mut parts_iter = third.unwrap_or(second).split_whitespace();
    let last = take_amount(&mut parts_iter)?;
    let bb = if third.is_some() {
        if ante_units == 0 {
            ante_units = last;
        }
        stake(second)?
    } else {
        last
    };
    for trailing in parts_iter {
        let t = trailing.trim_matches(|c: char| matches!(c, ',' | '(' | ')' | '[' | ']' | ':'));
        if t.is_empty() || t == "-" {
            continue;
        }
        let tl = t.to_ascii_lowercase();
        let is_cur_word = matches!(
            tl.as_str(),
            "usd"
                | "eur"
                | "gbp"
                | "cad"
                | "cny"
                | "brl"
                | "rub"
                | "usdt"
                | "usdc"
                | "chp"
                | "try"
                | "php"
                | "mxn"
                | "nzd"
                | "huf"
                | "ron"
                | "uah"
                | "kr"
                | "bgn"
                | "hrk"
                | "rsd"
                | "ars"
                | "clp"
                | "cop"
                | "pen"
                | "thb"
                | "vnd"
                | "myr"
                | "sgd"
                | "hkd"
                | "twd"
                | "zar"
                | "ils"
                | "aed"
                | "sek"
                | "czk"
                | "aud"
                | "chf"
                | "pln"
                | "dkk"
                | "nok"
                | "inr"
                | "jpy"
                | "krw"
                | "play"
                | "money"
                | "chips"
                | "cap"
                | "real"
                | "sc"
                | "gc"
        );
        let has_cur_amt = (t.starts_with(['$', '€', '£', '¥', '₮', '₽'])
            || t.ends_with(['$', '€', '£', '¥', '₮', '₽'])
            || tl.starts_with("us$")
            || tl.starts_with("c$")
            || tl.starts_with("r$"))
            && parse_units(t).is_some();
        if !is_cur_word && !has_cur_amt {
            return None;
        }
    }
    Some((sb, bb, ante_units))
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum CollectPotBucket {
    Main,
    Side(u8),
    Untagged,
}

/// Classify a `"collected X from ..."` tail into `(Main | Side(idx) | Untagged)`.
/// Explicit malformed or out-of-range side-pot indices (`side pot-0`, `side pot-xyz`,
/// `side pot-18446744073709551616`) fail closed with `QuarantineReason::ParseError`.
pub fn classify_collect_pot_bucket(rest: &str) -> Result<CollectPotBucket, QuarantineReason> {
    match pd_model::pot_layers::parse_collect_pot_bucket_strict(rest)
        .map_err(QuarantineReason::ParseError)?
    {
        Some(0) => Ok(CollectPotBucket::Main),
        Some(idx) => u8::try_from(idx)
            .map(CollectPotBucket::Side)
            .map_err(|_| QuarantineReason::ParseError("side pot index overflow".to_string())),
        None => Ok(CollectPotBucket::Untagged),
    }
}

/// Resolve collect `board_idx` (`0..=2`), rejecting malformed (`board 1.5`, `board: 0`, `board xyz`)
/// or multiple/conflicting explicit `board` qualifiers (`on board 1 and board 2`).
pub fn parse_collect_board_idx(
    rest: &str,
    default_bidx: u8,
    is_rit: bool,
    is_side_pot: bool,
    allow_pot_dash_without_rit: bool,
) -> Result<u8, QuarantineReason> {
    pd_model::pot_layers::parse_collect_board_idx_strict(
        rest,
        default_bidx,
        is_rit,
        is_side_pot,
        allow_pot_dash_without_rit,
    )
    .map_err(QuarantineReason::ParseError)
}

/// Validates that the trailing text after a collected amount contains ONLY allowed pot/board
/// qualifiers and zero secondary monetary amounts, fees, or extra collection clauses (`R14-P1-04`).
pub fn validate_collect_tail_after_amount(after_amt: &str) -> Result<(), QuarantineReason> {
    let norm = pd_model::pot_layers::normalize_summary_ws(after_amt);
    let t = norm.trim();
    if t.is_empty() {
        return Ok(());
    }
    if t.contains('|')
        || t.contains(';')
        || t.chars()
            .any(|c| matches!(c, '$' | '€' | '£' | '¥' | '₮' | '₽'))
    {
        return Err(QuarantineReason::ParseError(format!(
            "collect line contains unexpected trailing fee or monetary clause `{t}`"
        )));
    }
    #[derive(Copy, Clone, Eq, PartialEq)]
    enum TailExpect {
        None,
        Side,
        Main,
        SidePot,
        BarePot,
        Board,
    }
    let toks: Vec<&str> = t.split_whitespace().collect();
    let last_tok_idx = toks.len().saturating_sub(1);
    let mut expect = TailExpect::None;
    for (tok_idx, &raw_tok) in toks.iter().enumerate() {
        if raw_tok.contains(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',')) {
            return Err(QuarantineReason::ParseError(format!(
                "invalid collect qualifier punctuation `{raw_tok}` in `{t}`"
            )));
        }
        // Only strip at most one terminal `.` on the very last token; never strip `:` or
        // mid-phrase periods (`side: pot`, `side. pot`, `main: pot` must quarantine).
        let stripped_outer = if tok_idx == last_tok_idx {
            raw_tok.strip_suffix('.').unwrap_or(raw_tok)
        } else {
            raw_tok
        };
        if stripped_outer.is_empty() {
            return Err(QuarantineReason::ParseError(format!(
                "invalid collect punctuation token `{raw_tok}` in `{t}`"
            )));
        }
        let lo = stripped_outer.to_ascii_lowercase();
        if let Some(after_board) = lo.strip_prefix("board:") {
            if expect == TailExpect::None && matches!(after_board, "1" | "2" | "3") {
                continue;
            }
            return Err(QuarantineReason::ParseError(format!(
                "invalid collect tail token `{raw_tok}`"
            )));
        }
        if let Some(after_dash) = lo
            .strip_prefix("pot-")
            .or_else(|| lo.strip_prefix("pot#"))
            .or_else(|| lo.strip_prefix("pot:"))
        {
            let valid_side_idx = expect == TailExpect::Side
                && !after_dash.is_empty()
                && !after_dash.starts_with('0')
                && after_dash.bytes().all(|b| b.is_ascii_digit())
                && after_dash.parse::<u8>().is_ok_and(|n| n >= 1);
            let valid_board_idx = expect == TailExpect::None && matches!(after_dash, "1" | "2" | "3");
            if valid_side_idx || valid_board_idx {
                expect = TailExpect::None;
                continue;
            }
            return Err(QuarantineReason::ParseError(format!(
                "invalid collect pot index `{raw_tok}` in `{t}`"
            )));
        }
        if lo == "side-pot" {
            if expect != TailExpect::None {
                return Err(QuarantineReason::ParseError(format!(
                    "unexpected collect token `{raw_tok}` in `{t}`"
                )));
            }
            expect = TailExpect::SidePot;
            continue;
        }
        if lo == "main-pot" {
            if expect != TailExpect::None {
                return Err(QuarantineReason::ParseError(format!(
                    "unexpected collect token `{raw_tok}` in `{t}`"
                )));
            }
            expect = TailExpect::None;
            continue;
        }
        if let Some(rest_sp) = lo.strip_prefix("side-pot-") {
            if expect == TailExpect::None
                && !rest_sp.is_empty()
                && !rest_sp.starts_with('0')
                && rest_sp.bytes().all(|b| b.is_ascii_digit())
                && rest_sp.parse::<u8>().is_ok_and(|n| n >= 1)
            {
                continue;
            }
            return Err(QuarantineReason::ParseError(format!(
                "invalid collect side-pot index `{raw_tok}` in `{t}`"
            )));
        }
        if expect == TailExpect::SidePot {
            let idx_str = lo
                .strip_prefix('#')
                .or_else(|| lo.strip_prefix('-'))
                .or_else(|| lo.strip_prefix(':'))
                .unwrap_or(&lo);
            if !idx_str.is_empty()
                && !idx_str.starts_with('0')
                && idx_str.bytes().all(|b| b.is_ascii_digit())
                && idx_str.parse::<u8>().is_ok_and(|n| n >= 1)
            {
                expect = TailExpect::None;
                continue;
            }
        } else if expect == TailExpect::Board {
            let idx_str = lo
                .strip_prefix('#')
                .or_else(|| lo.strip_prefix('-'))
                .or_else(|| lo.strip_prefix(':'))
                .unwrap_or(&lo);
            if matches!(idx_str, "1" | "2" | "3") {
                expect = TailExpect::None;
                continue;
            }
            return Err(QuarantineReason::ParseError(format!(
                "invalid collect board index `{raw_tok}` in `{t}`"
            )));
        } else if expect == TailExpect::BarePot
            && lo.chars().next().is_some_and(|c| {
                matches!(c, '#' | '-' | ':' | '(') || c.is_ascii_digit()
            })
        {
            return Err(QuarantineReason::ParseError(format!(
                "invalid collect pot index `{raw_tok}` in `{t}`"
            )));
        }
        match lo.as_str() {
            "pot" => {
                expect = match expect {
                    TailExpect::Side => TailExpect::SidePot,
                    TailExpect::Main => TailExpect::None,
                    TailExpect::None => TailExpect::BarePot,
                    TailExpect::SidePot | TailExpect::BarePot | TailExpect::Board => {
                        return Err(QuarantineReason::ParseError(format!(
                            "unexpected collect token `{raw_tok}` in `{t}`"
                        )));
                    }
                };
            }
            "side" => {
                if !matches!(expect, TailExpect::None | TailExpect::SidePot | TailExpect::BarePot) {
                    return Err(QuarantineReason::ParseError(format!(
                        "unexpected collect token `{raw_tok}` in `{t}`"
                    )));
                }
                expect = TailExpect::Side;
            }
            "main" => {
                if !matches!(expect, TailExpect::None | TailExpect::SidePot | TailExpect::BarePot) {
                    return Err(QuarantineReason::ParseError(format!(
                        "unexpected collect token `{raw_tok}` in `{t}`"
                    )));
                }
                expect = TailExpect::Main;
            }
            "board" => {
                if matches!(expect, TailExpect::Side | TailExpect::Main | TailExpect::Board) {
                    return Err(QuarantineReason::ParseError(format!(
                        "unexpected collect token `{raw_tok}` in `{t}`"
                    )));
                }
                expect = TailExpect::Board;
            }
            "from" | "the" | "on" | "in" | "at" | "for" | "hand" | "high" | "low" | "hi"
            | "lo" | "split" => {
                if matches!(expect, TailExpect::Side | TailExpect::Main | TailExpect::Board) {
                    return Err(QuarantineReason::ParseError(format!(
                        "incomplete collect qualifier before `{raw_tok}` in `{t}`"
                    )));
                }
                expect = TailExpect::None;
            }
            _ => {
                return Err(QuarantineReason::ParseError(format!(
                    "collect line contains unexpected trailing clause `{raw_tok}` in `{t}`"
                )));
            }
        }
    }
    if matches!(expect, TailExpect::Side | TailExpect::Main | TailExpect::Board) {
        return Err(QuarantineReason::ParseError(format!(
            "collect line ends with incomplete qualifier in `{t}`"
        )));
    }
    Ok(())
}

fn add_units_checked(dst: &mut Units, delta: Units) -> Result<(), QuarantineReason> {
    if delta > 0 {
        *dst = dst
            .checked_add(delta)
            .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
    }
    Ok(())
}

pub fn record_collect_bucket(
    buckets: &mut Vec<((u8, CollectPotBucket), Units, u32)>,
    bidx: u8,
    bucket: CollectPotBucket,
    amt: Units,
    seat_idx: usize,
) -> Result<(), QuarantineReason> {
    let seat_bit = if seat_idx < 32 { 1u32 << (seat_idx as u32) } else { 0 };
    if let Some((_, sum, mask)) = buckets.iter_mut().find(|(k, _, _)| *k == (bidx, bucket)) {
        *sum = sum
            .checked_add(amt)
            .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
        *mask |= seat_bit;
    } else {
        buckets.push(((bidx, bucket), amt, seat_bit));
    }
    Ok(())
}

/// Build exact structural pot layers and per-seat collected amounts (indexed by original `seats` slice).
pub fn build_exact_layers_and_collected(
    seats: &[RawSeat],
    events: &[RawEvent],
    total_put: &[Units],
) -> Result<(Vec<ExactPotLayer>, Vec<Units>), QuarantineReason> {
    let n = seats.len().min(32);
    let mut seat_no_to_idx = [0xFFu8; 32];
    for (i, s) in seats.iter().take(n).enumerate() {
        let sno = s.seat_no as usize;
        if sno < seat_no_to_idx.len() {
            seat_no_to_idx[sno] = i as u8;
        }
    }
    let mut ante_in = vec![0 as Units; n];
    let mut dead_blind_in = vec![0 as Units; n];
    let mut returned = vec![0 as Units; n];
    let mut collected = vec![0 as Units; n];
    let mut folded_mask: u32 = 0;

    for ev in events {
        let sno = ev.actor_seat as usize;
        if sno >= seat_no_to_idx.len() {
            continue;
        }
        let idx = seat_no_to_idx[sno] as usize;
        if idx >= n {
            continue;
        }
        match ev.action {
            ActionKind::PostAnte => add_units_checked(&mut ante_in[idx], ev.amount)?,
            ActionKind::PostDead => add_units_checked(&mut dead_blind_in[idx], ev.amount)?,
            ActionKind::UncalledReturn => add_units_checked(&mut returned[idx], ev.amount)?,
            ActionKind::Fold => folded_mask |= 1u32 << idx,
            ActionKind::Collect => add_units_checked(&mut collected[idx], ev.amount)?,
            _ => {}
        }
    }
    let mut live_in = vec![0 as Units; n];
    for i in 0..n {
        let tp = total_put.get(i).copied().unwrap_or(0);
        let net_put = (tp - returned[i]).max(0);
        if ante_in[i] > net_put {
            ante_in[i] = net_put;
        }
        let rem_after_ante = (net_put - ante_in[i]).max(0);
        if dead_blind_in[i] > rem_after_ante {
            dead_blind_in[i] = rem_after_ante;
        }
        live_in[i] = (rem_after_ante - dead_blind_in[i]).max(0);
    }
    let layers = compute_exact_pot_layers(n, &ante_in, &dead_blind_in, &live_in, folded_mask);
    Ok((layers, collected))
}

/// Computes per-seat 7-card NLH showdown hand ranks when single-board NLH reaches river with revealed hole cards.
pub fn compute_nlh_showdown_ranks(
    game_type: GameType,
    seats: &[RawSeat],
    boards: &BoardSet,
    is_rit: bool,
) -> Option<Vec<Option<u32>>> {
    if game_type != GameType::Nlh || is_rit || boards.lens[1] != 0 || boards.lens[0] != 5 {
        return None;
    }
    let board = boards.boards[0];
    let ranks: Vec<Option<u32>> = seats
        .iter()
        .map(|s| {
            if s.hole_cards.len == 2 {
                eval_nlh_7([s.hole_cards.cards[0], s.hole_cards.cards[1]], board)
            } else {
                None
            }
        })
        .collect();
    if ranks.iter().any(Option::is_some) {
        Some(ranks)
    } else {
        None
    }
}

/// Validate declared summary pot fields (`Total pot`, `Main pot`, `Side pot`), per-pot payout caps,
/// per-layer eligibility, joint multi-layer payout feasibility, and strict split-pot rounding tolerance.
#[allow(clippy::too_many_arguments)]
pub fn validate_reported_pot_and_buckets(
    summary_pot: &SummaryPotLine,
    exact_layers: &[ExactPotLayer],
    collected_per_seat: &[Units],
    base_net_pot: Units,
    rake_units: Units,
    splash_fee_units: Units,
    jackpot_units: Units,
    splash_dropped_units: Units,
    is_rit: bool,
    extra_boards_present: bool,
    chip_tolerance: Units,
    bb_units: Units,
    collect_buckets: &[((u8, CollectPotBucket), Units, u32)],
    seat_collects: &[(u8, CollectPotBucket, usize, Units)],
    nlh_showdown_ranks: Option<&[Option<u32>]>,
    allow_gg_single_layer_side_split: bool,
) -> Result<(), pd_model::QuarantineReason> {
    validate_reported_pot_and_buckets_for_currency(
        summary_pot,
        exact_layers,
        collected_per_seat,
        base_net_pot,
        rake_units,
        splash_fee_units,
        jackpot_units,
        splash_dropped_units,
        is_rit,
        extra_boards_present,
        chip_tolerance,
        chip_tolerance >= UNIT_SCALE,
        bb_units,
        collect_buckets,
        seat_collects,
        nlh_showdown_ranks,
        allow_gg_single_layer_side_split,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn validate_reported_pot_and_buckets_for_currency(
    summary_pot: &SummaryPotLine,
    exact_layers: &[ExactPotLayer],
    collected_per_seat: &[Units],
    base_net_pot: Units,
    rake_units: Units,
    splash_fee_units: Units,
    jackpot_units: Units,
    splash_dropped_units: Units,
    is_rit: bool,
    extra_boards_present: bool,
    chip_tolerance: Units,
    is_chip_currency: bool,
    bb_units: Units,
    collect_buckets: &[((u8, CollectPotBucket), Units, u32)],
    seat_collects: &[(u8, CollectPotBucket, usize, Units)],
    nlh_showdown_ranks: Option<&[Option<u32>]>,
    allow_gg_single_layer_side_split: bool,
) -> Result<(), pd_model::QuarantineReason> {
    validate_reported_pot_and_buckets_with_showdown(
        summary_pot,
        exact_layers,
        collected_per_seat,
        base_net_pot,
        rake_units,
        splash_fee_units,
        jackpot_units,
        splash_dropped_units,
        is_rit,
        extra_boards_present,
        chip_tolerance,
        is_chip_currency,
        bb_units,
        collect_buckets,
        seat_collects,
        nlh_showdown_ranks,
        None,
        allow_gg_single_layer_side_split,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn validate_reported_pot_and_buckets_with_showdown(
    summary_pot: &SummaryPotLine,
    exact_layers: &[ExactPotLayer],
    collected_per_seat: &[Units],
    base_net_pot: Units,
    rake_units: Units,
    splash_fee_units: Units,
    jackpot_units: Units,
    splash_dropped_units: Units,
    is_rit: bool,
    extra_boards_present: bool,
    chip_tolerance: Units,
    is_chip_currency: bool,
    bb_units: Units,
    collect_buckets: &[((u8, CollectPotBucket), Units, u32)],
    seat_collects: &[(u8, CollectPotBucket, usize, Units)],
    nlh_showdown_ranks: Option<&[Option<u32>]>,
    showdown_ctx: Option<&NlhShowdownContext>,
    allow_gg_single_layer_side_split: bool,
) -> Result<(), pd_model::QuarantineReason> {
    validate_reported_pot_and_buckets_with_options(
        summary_pot,
        exact_layers,
        collected_per_seat,
        base_net_pot,
        rake_units,
        splash_fee_units,
        jackpot_units,
        splash_dropped_units,
        is_rit,
        extra_boards_present,
        chip_tolerance,
        is_chip_currency,
        bb_units,
        collect_buckets,
        seat_collects,
        nlh_showdown_ranks,
        showdown_ctx,
        allow_gg_single_layer_side_split,
        false,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn validate_reported_pot_and_buckets_with_options(
    summary_pot: &SummaryPotLine,
    exact_layers: &[ExactPotLayer],
    collected_per_seat: &[Units],
    base_net_pot: Units,
    rake_units: Units,
    splash_fee_units: Units,
    jackpot_units: Units,
    splash_dropped_units: Units,
    is_rit: bool,
    extra_boards_present: bool,
    chip_tolerance: Units,
    is_chip_currency: bool,
    bb_units: Units,
    collect_buckets: &[((u8, CollectPotBucket), Units, u32)],
    seat_collects: &[(u8, CollectPotBucket, usize, Units)],
    nlh_showdown_ranks: Option<&[Option<u32>]>,
    showdown_ctx: Option<&NlhShowdownContext>,
    allow_gg_single_layer_side_split: bool,
    allow_net_reported_total: bool,
    allow_wpn_full_rem_split: bool,
) -> Result<(), pd_model::QuarantineReason> {
    if let Some(err_msg) = summary_pot.first_error() {
        return Err(pd_model::QuarantineReason::ParseError(err_msg));
    }
    let reported_pot = summary_pot.total_pot.as_ref();
    let declared_main_pot = summary_pot.main_pot;
    let declared_side_pots = &summary_pot.side_pots;
    let fees_i: i128 =
        (rake_units as i128) + (splash_fee_units as i128) + (jackpot_units as i128);
    if fees_i < 0 || fees_i > i64::MAX as i128 {
        return Err(pd_model::QuarantineReason::ParseError(
            "aggregate fee overflow".to_string(),
        ));
    }
    let fees = fees_i as Units;

    let has_explicit_same_pot_split = collect_buckets
        .iter()
        .any(|&((_, b), _, mask)| !matches!(b, CollectPotBucket::Untagged) && mask.count_ones() >= 2);
    let mut joint_split = false;

    if !is_rit && !extra_boards_present {
        if collect_buckets.iter().any(|&((bidx, _), _, _)| bidx != 0)
            || seat_collects.iter().any(|&(bidx, _, _, _)| bidx != 0)
        {
            return Err(pd_model::QuarantineReason::ParseError(
                "collect references nonexistent secondary board in single-board hand".to_string(),
            ));
        }
        let mut main_collected_i: i128 = 0;
        let mut main_mask: u32 = 0;
        let mut side_collected_i: i128 = 0;
        let mut side_mask: u32 = 0;
        let mut any_side_split = false;
        let mut used_single_layer_side1_fallback = false;

        for &((bidx, bucket), amt, mask) in collect_buckets {
            if bidx != 0 {
                continue;
            }
            match bucket {
                CollectPotBucket::Untagged => {}
                CollectPotBucket::Main => {
                    if exact_layers.is_empty() {
                        return Err(pd_model::QuarantineReason::InvalidAction(
                            "collected from main pot without active pot layer".to_string(),
                        ));
                    }
                    if (mask & !exact_layers[0].eligible_mask) != 0 {
                        return Err(pd_model::QuarantineReason::InvalidAction(
                            "ineligible player collected from main pot".to_string(),
                        ));
                    }
                    let m_tol = if (mask.count_ones() >= 2 && fees > 0) || splash_dropped_units > 0 {
                        chip_tolerance
                    } else {
                        0
                    };
                    if (amt as i128)
                        > (exact_layers[0].gross_units as i128)
                            + (splash_dropped_units as i128)
                            + (m_tol as i128)
                    {
                        return Err(pd_model::QuarantineReason::ChipImbalance {
                            imbalance_units: amt - exact_layers[0].gross_units,
                            bb_units,
                        });
                    }
                    main_collected_i += amt as i128;
                    main_mask |= mask;
                }
                CollectPotBucket::Side(k) => {
                    if k == 0 {
                        return Err(pd_model::QuarantineReason::ParseError(format!(
                            "collected from missing side pot {k}"
                        )));
                    }
                    let Some(layer) = exact_layers.get(k as usize) else {
                        // Real GGPoker Tournament / PKO hands can split a single structural pot into
                        // `from main pot` + `from side pot` without declaring side pots in SUMMARY.
                        if allow_gg_single_layer_side_split
                            && k == 1
                            && exact_layers.len() == 1
                            && declared_main_pot.is_none()
                            && declared_side_pots.is_empty()
                            && collect_buckets
                                .iter()
                                .any(|&((b, bkt), _, _)| b == 0 && bkt == CollectPotBucket::Main)
                        {
                            let layer0 = &exact_layers[0];
                            if (mask & !layer0.eligible_mask) != 0 {
                                return Err(pd_model::QuarantineReason::InvalidAction(format!(
                                    "ineligible player collected from side pot {k}"
                                )));
                            }
                            used_single_layer_side1_fallback = true;
                            side_mask |= mask;
                            side_collected_i += amt as i128;
                            if mask.count_ones() >= 2 {
                                any_side_split = true;
                            }
                            continue;
                        }
                        return Err(pd_model::QuarantineReason::ParseError(format!(
                            "collected from non-existent side pot {k}"
                        )));
                    };
                    if (mask & !layer.eligible_mask) != 0 {
                        return Err(pd_model::QuarantineReason::InvalidAction(format!(
                            "ineligible player collected from side pot {k}"
                        )));
                    }
                    let k_tol = if mask.count_ones() >= 2 && fees > 0 { chip_tolerance } else { 0 };
                    if (amt as i128) > (layer.gross_units as i128) + (k_tol as i128) {
                        return Err(pd_model::QuarantineReason::ChipImbalance {
                            imbalance_units: amt - layer.gross_units,
                            bb_units,
                        });
                    }
                    if let Some(&declared_k) =
                        k.checked_sub(1).and_then(|idx| declared_side_pots.get(idx as usize))
                    {
                        if (amt as i128) > (declared_k as i128) + (k_tol as i128) {
                            return Err(pd_model::QuarantineReason::ChipImbalance {
                                imbalance_units: amt - declared_k,
                                bb_units,
                            });
                        }
                    }
                    side_collected_i += amt as i128;
                    side_mask |= mask;
                    if mask.count_ones() >= 2 {
                        any_side_split = true;
                    }
                }
            }
        }

        if used_single_layer_side1_fallback {
            let combined_tol =
                if ((main_mask | side_mask).count_ones() >= 2 && fees > 0) || splash_dropped_units > 0 {
                    chip_tolerance
                } else {
                    0
                };
            if main_collected_i + side_collected_i
                > (exact_layers[0].gross_units as i128)
                    + (splash_dropped_units as i128)
                    + (combined_tol as i128)
            {
                return Err(pd_model::QuarantineReason::ChipImbalance {
                    imbalance_units: ((main_collected_i + side_collected_i)
                        - (exact_layers[0].gross_units as i128))
                        .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                    bb_units,
                });
            }
        }

        if let Some(mp) = declared_main_pot {
            let main_tol = if (main_mask.count_ones() >= 2 && fees > 0) || splash_dropped_units > 0 {
                chip_tolerance
            } else {
                0
            };
            if main_collected_i
                > (mp as i128) + (splash_dropped_units as i128) + (main_tol as i128)
            {
                return Err(pd_model::QuarantineReason::ChipImbalance {
                    imbalance_units: (main_collected_i - (mp as i128))
                        .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                    bb_units,
                });
            }
        }
        if !declared_side_pots.is_empty()
            && declared_side_pots.len() + 1 == exact_layers.len()
        {
            let declared_side_sum_i: i128 = declared_side_pots.iter().map(|&v| v as i128).sum();
            let side_tol = if any_side_split && fees > 0 { chip_tolerance } else { 0 };
            if side_collected_i > declared_side_sum_i + (side_tol as i128) {
                return Err(pd_model::QuarantineReason::ChipImbalance {
                    imbalance_units: (side_collected_i - declared_side_sum_i)
                        .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                    bb_units,
                });
            }
        }

        let mut explicit_seat_layer: Vec<(usize, usize, Units)> = Vec::new();
        for &(bidx, bucket, sidx, amt) in seat_collects {
            if bidx != 0 || amt <= 0 {
                continue;
            }
            match bucket {
                CollectPotBucket::Main => explicit_seat_layer.push((sidx, 0, amt)),
                CollectPotBucket::Side(k) => {
                    let layer_idx = if used_single_layer_side1_fallback && k == 1 {
                        0
                    } else {
                        k as usize
                    };
                    explicit_seat_layer.push((sidx, layer_idx, amt));
                }
                CollectPotBucket::Untagged => {}
            }
        }

        let eff_ranks = showdown_ctx
            .map(|c| c.ranks.as_slice())
            .or(nlh_showdown_ranks);
        let winners_count = collected_per_seat.iter().filter(|&&c| c > 0).count();
        joint_split = match check_joint_payout_feasibility_with_showdown(
            exact_layers,
            collected_per_seat,
            &explicit_seat_layer,
            fees,
            splash_dropped_units,
            chip_tolerance,
            is_chip_currency,
            Some(DeclaredPotBreakdown {
                main_pot: declared_main_pot,
                side_pots: declared_side_pots,
            }),
            eff_ranks,
            showdown_ctx,
        ) {
            Ok(split) => split,
            Err(excess) => {
                if allow_wpn_full_rem_split
                    && excess == 1
                    && fees == 0
                    && splash_dropped_units == 0
                    && exact_layers.len() == 1
                    && winners_count >= 3
                    && pd_model::pot_layers::is_wpn_single_pot_full_rem_split(
                        &exact_layers[0],
                        collected_per_seat,
                        &explicit_seat_layer,
                        winners_count,
                        eff_ranks,
                    )
                {
                    true
                } else {
                    return Err(pd_model::QuarantineReason::ChipImbalance {
                        imbalance_units: excess,
                        bb_units,
                    });
                }
            }
        };
    }

    let has_same_pot_split = has_explicit_same_pot_split || joint_split;
    let chip_tol = if (has_same_pot_split && fees > 0)
        || is_rit
        || extra_boards_present
        || splash_dropped_units > 0
    {
        chip_tolerance
    } else {
        0
    };
    let actual_gross_i: i128 = (base_net_pot as i128) + (splash_dropped_units as i128);
    if let Some(Ok(reported_ref)) = reported_pot {
        let reported_i = *reported_ref as i128;
        let base_net_i = base_net_pot as i128;
        let net_reported_ok =
            allow_net_reported_total && (actual_gross_i - fees_i - reported_i).abs() <= chip_tol as i128;
        if !net_reported_ok
            && (actual_gross_i - reported_i).abs() > chip_tol as i128
            && (splash_dropped_units == 0 || (base_net_i - reported_i).abs() > chip_tol as i128)
        {
            return Err(pd_model::QuarantineReason::ChipImbalance {
                imbalance_units: (reported_i - actual_gross_i)
                    .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                bb_units,
            });
        }
        if !is_rit && !extra_boards_present {
            if let Some(mp) = declared_main_pot {
                if !declared_side_pots.is_empty() {
                    let parts_sum_i: i128 =
                        (mp as i128) + declared_side_pots.iter().map(|&v| v as i128).sum::<i128>();
                    let full_layer_decl = declared_side_pots.len() + 1 == exact_layers.len();
                    let parts_bad = if declared_side_pots.len() + 1 < exact_layers.len() {
                        parts_sum_i > reported_i + chip_tol as i128
                            && (!allow_net_reported_total
                                || parts_sum_i > reported_i + fees_i + chip_tol as i128)
                    } else if full_layer_decl {
                        (reported_i - parts_sum_i).abs() > chip_tol as i128
                            && (reported_i - fees_i - parts_sum_i).abs() > chip_tol as i128
                            && (!allow_net_reported_total
                                || (reported_i + fees_i - parts_sum_i).abs() > chip_tol as i128)
                    } else {
                        (reported_i - parts_sum_i).abs() > chip_tol as i128
                            && (reported_i - fees_i - parts_sum_i).abs() > chip_tol as i128
                    };
                    if parts_bad {
                        return Err(pd_model::QuarantineReason::ChipImbalance {
                            imbalance_units: (parts_sum_i - reported_i)
                                .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                            bb_units,
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

/// Parse `"Total pot X ... | Rake Y | ..."` summary line.
/// Returns `(total_pot, rake, splash_fee, jackpot_plus_extras)`.
pub fn parse_summary_pot_line(line: &str) -> (Option<Units>, Units, Units, Units) {
    let strict = parse_summary_pot_line_strict(line);
    (
        strict.total_pot.and_then(|res| res.ok()),
        strict.rake,
        strict.splash_fee,
        strict.jackpot,
    )
}

/// Prefixes recognized by Group B for converted PokerStars/GG headers. These
/// take precedence over heuristics such as fee columns and currency symbols.
pub(crate) fn is_converted_room_table(table_name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "WPN_", "IP_", "CHC_", "WPT_", "WPTG_", "PKNG_", "CGG_", "SPMA_",
        "PPP_", "PDOM_", "XPK_", "VBET_",
    ];
    PREFIXES.iter().any(|prefix| {
        table_name.as_bytes().get(..prefix.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix.as_bytes()))
    })
}

/// Check if a `Table '...'` name prefix belongs to another room (non-PokerStars).
pub fn is_foreign_ps_table_prefix(table_name: &str) -> bool {
    table_name.starts_with("GG ")
        || table_name.starts_with("CPR_")
        || table_name.starts_with("BON ")
        || table_name.starts_with("PBRS_")
        || is_converted_room_table(table_name)
}

/// Helper to safely parse hole cards without overwriting an existing full hand with a shorter one.
pub fn merge_hole_cards(dst: &mut HoleCards, src: HoleCards) {
    if src.len > dst.len {
        *dst = src;
    }
}

/// Strict hole-card merge checking max card count for `game_type` and rejecting conflicting
/// non-empty card sets for the same seat (`R17-P1-03`).
pub fn merge_hole_cards_checked(
    dst: &mut HoleCards,
    src: HoleCards,
    game_type: GameType,
) -> Result<(), QuarantineReason> {
    if src.is_empty() {
        return Ok(());
    }
    let max_cards: u8 = match game_type {
        GameType::Nlh | GameType::ShortDeck => 2,
        GameType::Plo4 | GameType::Plo6 => 6,
        GameType::Plo5 => 5,
    };
    if src.len > max_cards {
        return Err(QuarantineReason::ParseError(format!(
            "seat received {} hole cards in {:?} (max {max_cards})",
            src.len, game_type
        )));
    }
    let src_slice = src.as_slice();
    for i in 0..src_slice.len() {
        if !src_slice[i].is_valid() {
            return Err(QuarantineReason::ParseError("invalid hole card".into()));
        }
        for j in (i + 1)..src_slice.len() {
            if src_slice[i] == src_slice[j] {
                return Err(QuarantineReason::DuplicateCard(src_slice[i].to_string()));
            }
        }
    }
    if !dst.is_empty() {
        let dst_slice = dst.as_slice();
        let (shorter, longer) = if dst_slice.len() <= src_slice.len() {
            (dst_slice, src_slice)
        } else {
            (src_slice, dst_slice)
        };
        if !shorter.iter().all(|c| longer.contains(c)) {
            return Err(QuarantineReason::ParseError(
                "conflicting hole cards declared for seat".into(),
            ));
        }
    }
    if src.len > dst.len {
        *dst = src;
    }
    Ok(())
}

/// Quarantines unmatched body collection or actor cashout lines naming non-seated players (`R17-P1-14`).
pub fn detect_unknown_actor_collect_or_cashout(
    line: &str,
    bb_units: Units,
) -> Result<(), QuarantineReason> {
    let t = line.trim_start();
    if t.is_empty()
        || t.starts_with("Seat ")
        || t.starts_with("Table ")
        || t.starts_with("Dealt to ")
        || t.starts_with("***")
        || t.starts_with("Uncalled bet ")
        || t.starts_with("Total pot")
        || t.starts_with("Board ")
        || t.starts_with("PokerStars ")
        || t.starts_with("Poker Hand ")
        || t.starts_with("CoinPoker ")
        || t.starts_with("SPLASH ")
        || t.starts_with("Cash Drop")
        || t.contains(" said, \"")
    {
        return Ok(());
    }
    if let Some((_who, rest)) = t.split_once(" collected ") {
        let r = rest.trim_start();
        if r.starts_with(|c: char| {
            c.is_ascii_digit()
                || matches!(
                    c,
                    '$' | '€' | '£' | '¥' | '₮' | '₽' | '(' | '[' | '-' | '+' | '\u{2212}'
                )
        }) || contains_ascii_ci(r, b"from pot")
            || contains_ascii_ci(r, b"from side")
            || contains_ascii_ci(r, b"from main")
        {
            let imb = parse_leading_units(r).map(|v| v.abs().max(1)).unwrap_or(1);
            return Err(QuarantineReason::ChipImbalance {
                imbalance_units: imb,
                bb_units,
            });
        }
    }
    if contains_ascii_ci(t, b"receives cashout (")
        || contains_ascii_ci(t, b"pays cashout risk (")
        || contains_ascii_ci(t, b" cashed out the hand")
    {
        return Err(QuarantineReason::ChipImbalance {
            imbalance_units: 1,
            bb_units,
        });
    }
    Ok(())
}

/// Validates monotonic street progression, uniqueness, and board card consistency per runout board.
#[derive(Clone, Debug, Default)]
pub struct StreetProgression {
    /// Bitmask per board (`0..3`): bit 0 = HOLE CARDS, 1 = Flop, 2 = Turn, 3 = River, 4 = Showdown.
    seen_mask: [u8; 3],
    /// Maximum street index reached per board (`0 = Preflop`, `1 = Flop`, `2 = Turn`, `3 = River`, `4 = Showdown`).
    max_st: [u8; 3],
}

impl StreetProgression {
    pub fn on_hole_cards(&mut self) -> Result<(), QuarantineReason> {
        if (self.seen_mask[0] & (1 << 0)) != 0 || self.max_st[0] > 0 {
            return Err(QuarantineReason::InvalidAction(
                "duplicate or out-of-order HOLE CARDS header".into(),
            ));
        }
        self.seen_mask[0] |= 1 << 0;
        Ok(())
    }

    pub fn on_showdown(&mut self, bidx: usize) -> Result<(), QuarantineReason> {
        let b = bidx.min(2);
        if (self.seen_mask[b] & (1 << 4)) != 0 {
            return Err(QuarantineReason::InvalidAction(format!(
                "duplicate SHOWDOWN header for board {b}"
            )));
        }
        self.seen_mask[b] |= 1 << 4;
        self.max_st[b] = self.max_st[b].max(4);
        Ok(())
    }

    pub fn apply_street_board(
        &mut self,
        bidx: usize,
        st: Street,
        cards: &[Card],
        boards: &mut BoardSet,
    ) -> Result<(), QuarantineReason> {
        let b = bidx.min(2);
        let st_u8 = st as u8;
        if !(1..=3).contains(&st_u8) {
            return Err(QuarantineReason::InvalidAction(format!(
                "invalid board street {:?}",
                st
            )));
        }
        let st_bit = 1u8 << st_u8;
        if (self.seen_mask[b] & st_bit) != 0 {
            return Err(QuarantineReason::InvalidAction(format!(
                "duplicate {:?} header for board {b}",
                st
            )));
        }
        if st_u8 <= self.max_st[b] {
            return Err(QuarantineReason::InvalidAction(format!(
                "out-of-order {:?} header after street {} on board {b}",
                st, self.max_st[b]
            )));
        }
        if b == 0 {
            if st == Street::Turn && (self.seen_mask[0] & (1 << 1)) == 0 {
                return Err(QuarantineReason::InvalidAction(
                    "TURN header without preceding FLOP on board 0".into(),
                ));
            }
            if st == Street::River && (self.seen_mask[0] & (1 << 2)) == 0 {
                return Err(QuarantineReason::InvalidAction(
                    "RIVER header without preceding TURN on board 0".into(),
                ));
            }
        }

        match st {
            Street::Flop => {
                if cards.len() != 3 {
                    return Err(QuarantineReason::InvalidAction(format!(
                        "invalid FLOP card count {} on board {b}",
                        cards.len()
                    )));
                }
                boards.set_board(b, cards);
            }
            Street::Turn => {
                if cards.len() == 4 {
                    if boards.lens[b] >= 3 && boards.board(b)[..3] != cards[..3] {
                        return Err(QuarantineReason::InvalidAction(format!(
                            "TURN board prefix mismatches FLOP on board {b}"
                        )));
                    }
                    boards.set_board(b, cards);
                } else if cards.len() == 1 {
                    if b > 0 && boards.lens[b] == 0 && boards.lens[0] >= 3 {
                        let prefix: Vec<Card> = boards.board(0)[..3].to_vec();
                        boards.set_board(b, &prefix);
                    }
                    if boards.lens[b] != 3 {
                        return Err(QuarantineReason::InvalidAction(format!(
                            "TURN card without 3-card FLOP on board {b}"
                        )));
                    }
                    boards.push_card(b, cards[0]);
                } else {
                    return Err(QuarantineReason::InvalidAction(format!(
                        "invalid TURN card count {} on board {b}",
                        cards.len()
                    )));
                }
            }
            Street::River => {
                if cards.len() == 5 {
                    if boards.lens[b] >= 4 && boards.board(b)[..4] != cards[..4] {
                        return Err(QuarantineReason::InvalidAction(format!(
                            "RIVER board prefix mismatches TURN on board {b}"
                        )));
                    }
                    boards.set_board(b, cards);
                } else if cards.len() == 1 {
                    if b > 0 && boards.lens[b] == 0 && boards.lens[0] >= 4 {
                        let prefix: Vec<Card> = boards.board(0)[..4].to_vec();
                        boards.set_board(b, &prefix);
                    }
                    if boards.lens[b] != 4 {
                        return Err(QuarantineReason::InvalidAction(format!(
                            "RIVER card without 4-card TURN on board {b}"
                        )));
                    }
                    boards.push_card(b, cards[0]);
                } else {
                    return Err(QuarantineReason::InvalidAction(format!(
                        "invalid RIVER card count {} on board {b}",
                        cards.len()
                    )));
                }
            }
            _ => unreachable!(),
        }

        self.seen_mask[b] |= st_bit;
        self.max_st[b] = st_u8;
        Ok(())
    }
}

/// Parse a required non-negative decimal/currency amount from the start of `rest` and return `(amount, remaining_tail)`.
pub fn consume_required_leading_units<'a>(
    rest: &'a str,
    label: &str,
) -> Result<(Units, &'a str), QuarantineReason> {
    let Some((amt, after)) = consume_leading_units(rest) else {
        return Err(QuarantineReason::ParseError(format!(
            "{label}: invalid or unparseable amount `{}`",
            rest.trim()
        )));
    };
    if amt < 0 {
        return Err(QuarantineReason::ParseError(format!(
            "{label}: negative amount `{}`",
            rest.trim()
        )));
    }
    Ok((amt, after))
}

/// Parse a required non-negative decimal/currency amount from the start of `rest`, failing closed on malformed or overflow values.
pub fn parse_required_leading_units(rest: &str, label: &str) -> Result<Units, QuarantineReason> {
    consume_required_leading_units(rest, label).map(|(amt, _)| amt)
}

/// Parse a strict collection line amount and validate that no secondary monetary or fee clause follows.
pub fn parse_required_collect_amount_and_validate_tail<'a>(
    rest: &'a str,
    label: &str,
) -> Result<(Units, &'a str), QuarantineReason> {
    let (amt, after) = consume_required_leading_units(rest, label)?;
    validate_collect_tail_after_amount(after)?;
    Ok((amt, after))
}

#[inline]
fn starts_with_word_ci(s: &str, prefix_lower: &[u8]) -> bool {
    let b = s.as_bytes();
    b.len() >= prefix_lower.len()
        && b[..prefix_lower.len()].eq_ignore_ascii_case(prefix_lower)
        && (b.len() == prefix_lower.len() || !b[prefix_lower.len()].is_ascii_alphanumeric())
}

#[inline]
fn is_currency_prefix_token(tok: &str) -> bool {
    matches!(
        tok,
        "$" | "€" | "£" | "₽" | "¥" | "₮" | "US$" | "CA$" | "AU$" | "NZ$" | "C$" | "R$"
    )
}

#[inline]
pub fn has_cashout_keyword(s: &str) -> bool {
    contains_ascii_ci(s, b"cashout")
        || contains_ascii_ci(s, b"cashed out")
        || contains_ascii_ci(s, b"insurance")
}

#[inline]
pub fn strip_action_keyword_ws<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(kw)?;
    if rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

#[inline]
fn strip_ascii_ci_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let pb = prefix.as_bytes();
    if s.as_bytes()
        .get(..pb.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(pb))
    {
        Some(&s[pb.len()..])
    } else {
        None
    }
}

/// Returns `true` when a cashout/insurance notice describes a declined, offered, pending, expired,
/// negated, or cancelled non-executed event.
pub fn is_cashout_declined_or_offer(s: &str) -> bool {
    const MARKERS: &[&[u8]] = &[
        b"declined",
        b"denied",
        b"refused",
        b"rejected",
        b"cancelled",
        b"canceled",
        b"not taken",
        b"not accepted",
        b"not purchased",
        b"not executed",
        b"didn't take",
        b"did not take",
        b"didn't accept",
        b"did not accept",
        b"no insurance",
        b"no cashout",
        b"never",
        b"unexecuted",
        b"unpurchased",
        b"unavailable",
        b"void",
        b"none",
        b"offered",
        b"offer",
        b"quote",
        b"quoted",
        b"pending",
        b"expired",
        b"available",
        b"estimate",
        b"preview",
        b"option",
        b"eligible",
        b"prompt",
        b"failed",
        b"timeout",
        b"skipped",
    ];
    if MARKERS.iter().any(|m| contains_ascii_ci(s, m)) {
        return true;
    }
    s.split(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
        .any(|w| w.eq_ignore_ascii_case("not"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedCashoutRecord {
    pub payout: Units,
    pub fee: Units,
    pub has_explicit_fee: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CashoutEntry {
    pub seat_idx: Option<usize>,
    pub payout: Units,
    pub fee: Units,
    pub risk: Units,
    pub has_explicit_fee: bool,
}

fn token_looks_monetary(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':' | '|'));
    if t.is_empty() {
        return false;
    }
    let first = t.chars().next().unwrap_or('\0');
    first.is_ascii_digit()
        || matches!(first, '+' | '-' | '$' | '€' | '£' | '₽' | '¥' | '₮')
        || t.starts_with("US$")
        || t.starts_with("CA$")
        || t.starts_with("AU$")
        || t.starts_with("NZ$")
        || t.starts_with("C$")
        || t.starts_with("R$")
}

fn is_known_cashout_connector_word(tok: &str) -> bool {
    let clean = tok
        .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':' | '|' | '.' | '!'))
        .to_ascii_lowercase();
    matches!(
        clean.as_str(),
        "" | "cash"
            | "out"
            | "cashout"
            | "insurance"
            | "ev"
            | "risk"
            | "fee"
            | "for"
            | "the"
            | "hand"
            | "from"
            | "pot"
            | "main"
            | "side"
            | "board"
            | "paid"
            | "pays"
            | "pay"
            | "received"
            | "receives"
            | "took"
            | "takes"
            | "taken"
            | "bought"
            | "buys"
            | "collected"
            | "won"
            | "all-in"
            | "allin"
            | "equity"
            | "with"
            | "to"
            | "of"
            | "in"
            | "on"
            | "usd"
            | "eur"
            | "gbp"
            | "cad"
            | "aud"
            | "nzd"
            | "cny"
            | "jpy"
            | "rub"
            | "sek"
            | "usdt"
            | "chips"
    )
}

fn parse_cashout_tail_inner(
    tail: &str,
    preset_payout: Option<Units>,
    ctx: &str,
    allow_unknown_prose_nonexec: bool,
) -> Result<Option<ParsedCashoutRecord>, QuarantineReason> {
    let tokens: Vec<&str> = tail
        .split(|c: char| c.is_whitespace() || matches!(c, '|' | '(' | ')' | '[' | ']'))
        .map(|t| t.trim_matches(|c: char| matches!(c, ',' | ';')))
        .filter(|t| !t.is_empty())
        .collect();
    let mut tidx = 0usize;

    let parse_amt_from_tokens = |tokens: &[&str],
                                 idx: &mut usize,
                                 inline_after_sep: Option<&str>,
                                 field_label: &str|
     -> Result<Units, QuarantineReason> {
        let first_raw = match inline_after_sep {
            Some(s) if !s.is_empty() => s,
            _ => {
                let Some(&tok) = tokens.get(*idx) else {
                    return Err(QuarantineReason::ParseError(format!(
                        "{ctx}: missing {field_label} amount"
                    )));
                };
                *idx += 1;
                tok
            }
        };
        let first = first_raw.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':'));
        if is_currency_prefix_token(first) {
            let Some(&num_tok) = tokens.get(*idx) else {
                return Err(QuarantineReason::ParseError(format!(
                    "{ctx}: invalid {field_label} `{first}`"
                )));
            };
            *idx += 1;
            let cleaned = num_tok.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':'));
            parse_units(cleaned).ok_or_else(|| {
                QuarantineReason::ParseError(format!(
                    "{ctx}: invalid {field_label} `{first} {num_tok}`"
                ))
            })
        } else {
            parse_units(first).ok_or_else(|| {
                QuarantineReason::ParseError(format!("{ctx}: invalid {field_label} `{first_raw}`"))
            })
        }
    };

    let payout = if let Some(p) = preset_payout {
        if p <= 0 {
            return Err(QuarantineReason::ParseError(format!(
                "{ctx}: non-positive cashout/insurance amount"
            )));
        }
        p
    } else {
        let amt = parse_amt_from_tokens(&tokens, &mut tidx, None, "payout")?;
        if amt <= 0 {
            return Err(QuarantineReason::ParseError(format!(
                "{ctx}: non-positive cashout/insurance amount"
            )));
        }
        amt
    };

    let mut fee_sum: i128 = 0;
    let mut saw_fee = false;
    let mut saw_unknown_prose = false;
    while let Some(&tok) = tokens.get(tidx) {
        tidx += 1;
        let tok_clean = tok.trim_end_matches('.');
        let fee_inline = strip_ascii_ci_prefix(tok_clean, "fee:")
            .or_else(|| strip_ascii_ci_prefix(tok_clean, "fee="))
            .or_else(|| {
                tok_clean
                    .trim_end_matches(|c| c == ':' || c == '=')
                    .eq_ignore_ascii_case("fee")
                    .then_some("")
            });
        if let Some(inline) = fee_inline {
            if saw_fee {
                return Err(QuarantineReason::ParseError(format!(
                    "{ctx}: duplicate fee declaration"
                )));
            }
            saw_fee = true;
            if inline.is_empty() && tokens.get(tidx) == Some(&"=") {
                tidx += 1;
            }
            let inline_arg = (!inline.is_empty()).then_some(inline);
            let f_amt = parse_amt_from_tokens(&tokens, &mut tidx, inline_arg, "fee")?;
            if f_amt < 0 {
                return Err(QuarantineReason::ParseError(format!(
                    "{ctx}: negative cashout/insurance fee"
                )));
            }
            fee_sum = fee_sum
                .checked_add(f_amt as i128)
                .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
            continue;
        }
        if tok_clean.contains('=') {
            return Err(QuarantineReason::ParseError(format!(
                "{ctx}: unsupported cashout parameter `{tok}`"
            )));
        }
        if is_currency_prefix_token(tok) || token_looks_monetary(tok) {
            let amt = if is_currency_prefix_token(tok) {
                let Some(&num_tok) = tokens.get(tidx) else {
                    return Err(QuarantineReason::ParseError(format!(
                        "{ctx}: invalid trailing amount `{tok}`"
                    )));
                };
                let cleaned = num_tok.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':'));
                parse_units(cleaned).ok_or_else(|| {
                    QuarantineReason::ParseError(format!(
                        "{ctx}: invalid trailing amount `{tok} {num_tok}`"
                    ))
                })?
            } else {
                let cleaned = tok.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':'));
                parse_units(cleaned).ok_or_else(|| {
                    QuarantineReason::ParseError(format!("{ctx}: invalid trailing amount `{tok}`"))
                })?
            };
            if amt < 0 {
                return Err(QuarantineReason::ParseError(format!(
                    "{ctx}: negative trailing cashout/insurance amount `{tok}`"
                )));
            }
            return Err(QuarantineReason::ParseError(format!(
                "{ctx}: unexpected extra cashout/insurance amount `{tok}`"
            )));
        }
        if !is_known_cashout_connector_word(tok) {
            saw_unknown_prose = true;
        }
    }

    if saw_unknown_prose {
        if allow_unknown_prose_nonexec {
            return Ok(None);
        }
        return Err(QuarantineReason::ParseError(format!(
            "{ctx}: unexpected trailing prose in cashout/insurance record"
        )));
    }

    if fee_sum < 0 || fee_sum > i64::MAX as i128 {
        return Err(QuarantineReason::ParseError("monetary sum overflow".to_string()));
    }
    Ok(Some(ParsedCashoutRecord {
        payout,
        fee: fee_sum as Units,
        has_explicit_fee: saw_fee,
    }))
}

/// Parses an executed cashout or insurance tail into exact `(payout, fee)`, failing closed on
/// missing/malformed payouts, malformed/negative/duplicate fees, or unparseable monetary tokens.
pub fn parse_cashout_tail_strict(
    tail: &str,
    preset_payout: Option<Units>,
    ctx: &str,
) -> Result<ParsedCashoutRecord, QuarantineReason> {
    Ok(parse_cashout_tail_inner(tail, preset_payout, ctx, false)?
        .expect("strict mode never returns Ok(None)"))
}

fn match_executed_cashout_verb_prefix(s: &str) -> Option<(&'static str, bool)> {
    const VERB_PREFIXES: &[(&[u8], &str, bool)] = &[
        (b"buys insurance", "buys insurance", true),
        (b"bought insurance", "bought insurance", true),
        (b"takes insurance", "takes insurance", true),
        (b"took insurance", "took insurance", true),
        (b"paid insurance", "paid insurance", true),
        (b"pays insurance", "pays insurance", true),
        (b"receives insurance", "receives insurance", false),
        (b"received insurance", "received insurance", false),
        (b"collected insurance", "collected insurance", false),
        (b"won insurance", "won insurance", false),
        (b"cashed out the hand for", "cashed out the hand for", false),
        (b"cashed out for", "cashed out for", false),
    ];
    VERB_PREFIXES
        .iter()
        .find(|(p, _, _)| starts_with_word_ci(s, p))
        .map(|(_, lit, is_risk)| (*lit, *is_risk))
}

fn match_direct_cashout_noun_prefix(s: &str) -> Option<&'static str> {
    const NOUN_PREFIXES: &[(&[u8], &str)] = &[
        (b"cashed out", "cashed out"),
        (b"cashout", "cashout"),
        (b"cash out", "cash out"),
        (b"insurance", "insurance"),
    ];
    NOUN_PREFIXES
        .iter()
        .find(|(p, _)| starts_with_word_ci(s, p))
        .map(|(_, lit)| *lit)
}

fn first_token_looks_monetary(rest: &str) -> bool {
    let norm = pd_model::pot_layers::normalize_summary_ws(rest);
    let trimmed = norm.trim_start().trim_start_matches(':').trim_start();
    let trimmed = if let Some(after) = strip_ascii_ci_prefix(trimmed, "for")
        .filter(|r| r.starts_with(' '))
        .or_else(|| strip_ascii_ci_prefix(trimmed, "paid").filter(|r| r.starts_with(' ')))
    {
        after.trim_start()
    } else {
        trimmed
    };
    let Some(first) = trimmed
        .split(|c: char| c.is_whitespace() || c == '|')
        .map(|t| t.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':')))
        .find(|t| !t.is_empty())
    else {
        return false;
    };
    is_currency_prefix_token(first) || token_looks_monetary(first)
}

/// Parses an actor-scoped cashout/insurance line. Only positively executed records emit
/// `CashoutEntry` values into `cashouts`; non-executed notices emit nothing;
/// malformed payouts/fees or invalid executed forms fail closed.
pub fn parse_actor_cashout_line(
    text: &str,
    sidx: usize,
    seat_active: &mut [bool],
    cashouts: &mut Vec<CashoutEntry>,
) -> Result<bool, QuarantineReason> {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("Receives Cashout (") {
        let Some(end) = rest.find(')') else {
            return Err(QuarantineReason::ParseError(
                "unclosed Receives Cashout amount".to_string(),
            ));
        };
        let inside = &rest[..end];
        let after_paren = &rest[end + 1..];
        if is_cashout_declined_or_offer(trimmed) {
            return Ok(true);
        }
        let _ = parse_required_leading_units(inside, "Receives Cashout")?;
        let combined = format!("{inside} {after_paren}");
        let rec = parse_cashout_tail_strict(&combined, None, "Receives Cashout")?;
        seat_active[sidx] = true;
        cashouts.push(CashoutEntry {
            seat_idx: Some(sidx),
            payout: rec.payout,
            fee: rec.fee,
            risk: 0,
            has_explicit_fee: rec.has_explicit_fee,
        });
        return Ok(true);
    }

    if let Some(rest) = trimmed.strip_prefix("Pays Cashout Risk (") {
        let Some(end) = rest.find(')') else {
            return Err(QuarantineReason::ParseError(
                "unclosed Pays Cashout Risk amount".to_string(),
            ));
        };
        let inside = &rest[..end];
        let after_paren = &rest[end + 1..];
        if is_cashout_declined_or_offer(trimmed) {
            return Ok(true);
        }
        let _ = parse_required_leading_units(inside, "Pays Cashout Risk")?;
        let combined = format!("{inside} {after_paren}");
        let rec = parse_cashout_tail_strict(&combined, None, "Pays Cashout Risk")?;
        seat_active[sidx] = true;
        cashouts.push(CashoutEntry {
            seat_idx: Some(sidx),
            payout: 0,
            fee: rec.fee,
            risk: rec.payout,
            has_explicit_fee: rec.has_explicit_fee,
        });
        return Ok(true);
    }

    if let Some((pref, is_outbound_risk)) = match_executed_cashout_verb_prefix(trimmed) {
        if is_cashout_declined_or_offer(trimmed) {
            return Ok(true);
        }
        let rest = trimmed[pref.len()..].trim_start().trim_start_matches(':').trim_start();
        let rec = parse_cashout_tail_strict(rest, None, pref)?;
        seat_active[sidx] = true;
        cashouts.push(CashoutEntry {
            seat_idx: Some(sidx),
            payout: if is_outbound_risk { 0 } else { rec.payout },
            fee: rec.fee,
            risk: if is_outbound_risk { rec.payout } else { 0 },
            has_explicit_fee: rec.has_explicit_fee,
        });
        return Ok(true);
    }

    let Some(pref) = match_direct_cashout_noun_prefix(trimmed) else {
        return Ok(false);
    };
    if is_cashout_declined_or_offer(trimmed) {
        return Ok(true);
    }
    let after_kw = trimmed[pref.len()..].trim_start().trim_start_matches(':').trim_start();
    if !first_token_looks_monetary(after_kw) {
        return Ok(true);
    }
    let paid_insurance_risk = pref.eq_ignore_ascii_case("insurance")
        && strip_ascii_ci_prefix(after_kw, "paid")
            .is_some_and(|r| r.starts_with(char::is_whitespace));
    let clean_tail = if let Some(after) = strip_ascii_ci_prefix(after_kw, "for")
        .filter(|r| r.starts_with(char::is_whitespace))
        .or_else(|| {
            strip_ascii_ci_prefix(after_kw, "paid").filter(|r| r.starts_with(char::is_whitespace))
        }) {
        after.trim_start()
    } else {
        after_kw
    };
    if let Some(rec) = parse_cashout_tail_inner(clean_tail, None, pref, true)? {
        seat_active[sidx] = true;
        cashouts.push(CashoutEntry {
            seat_idx: Some(sidx),
            payout: if paid_insurance_risk { 0 } else { rec.payout },
            fee: rec.fee,
            risk: if paid_insurance_risk { rec.payout } else { 0 },
            has_explicit_fee: rec.has_explicit_fee,
        });
    }
    Ok(true)
}

/// Validates standalone non-actor cashout/insurance records (`EV Cashout ...`, `Insurance ...`, `cashout ...`).
/// Returns `Ok(Some(rec))` ONLY for positively executed records with valid immediate monetary amounts;
/// non-executed notices return `Ok(None)`.
pub fn parse_standalone_cashout_record(
    line: &str,
) -> Result<Option<ParsedCashoutRecord>, QuarantineReason> {
    const PREFIXES: &[(&[u8], &str)] = &[
        (b"ev cashout", "ev cashout"),
        (b"all-in insurance", "all-in insurance"),
        (b"insurance", "insurance"),
        (b"cashout", "cashout"),
        (b"cash out", "cash out"),
    ];
    let t = line.trim_start();
    if t.starts_with("Seat ")
        || t.starts_with("Table ")
        || t.starts_with("Dealt to ")
        || t.starts_with("***")
        || t.starts_with("PokerStars ")
        || t.starts_with("Poker Hand ")
        || t.starts_with("Uncalled bet ")
    {
        return Ok(None);
    }
    let Some((_, pref)) = PREFIXES.iter().find(|(p, _)| starts_with_word_ci(t, p)) else {
        return Ok(None);
    };
    if is_cashout_declined_or_offer(t) {
        return Ok(None);
    }
    let after_kw = t[pref.len()..].trim_start().trim_start_matches(':').trim_start();
    if !first_token_looks_monetary(after_kw) {
        return Ok(None);
    }
    let paid_insurance_risk = pref.eq_ignore_ascii_case("insurance")
        && strip_ascii_ci_prefix(after_kw, "paid")
            .is_some_and(|r| r.starts_with(char::is_whitespace));
    if paid_insurance_risk {
        return Err(QuarantineReason::ParseError(
            "standalone `Insurance paid` has no identified recipient actor".to_string(),
        ));
    }
    let clean_tail = if let Some(after) =
        strip_ascii_ci_prefix(after_kw, "for").filter(|r| r.starts_with(char::is_whitespace))
    {
        after.trim_start()
    } else {
        after_kw
    };
    parse_cashout_tail_inner(clean_tail, None, pref, true)
}

/// Evaluates every non-zero structural pot layer against explicit collects and executed cashouts (`R17-P1-16..18`, `R18-P1-14..15`).
/// Returns `Ok((all_layers_covered, winner_cashed_out_pot_i, non_winner_co_payout_i, non_winner_co_fee_i))`:
/// - `all_layers_covered` is `true` only if every positive-gross pot layer has either all showdown winners
///   cashing out OR at least one eligible contender/winner explicitly collecting `> 0`.
/// - `winner_cashed_out_pot_i` sums gross chips ONLY across layers whose showdown winners all cashed out
///   (and therefore legally forfeit pot collection in favor of house EV settlement).
/// - `non_winner_co_payout_i` / `non_winner_co_fee_i` sum cashout payouts/fees strictly for seats NOT already
///   accounted for by a winning `winner_cashed_out_pot_i` layer, eliminating side-pot double-counting.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_cashout_pot_layers(
    exact_layers: &[ExactPotLayer],
    collected_by_seat: &[Units],
    seat_collects: &[(u8, CollectPotBucket, usize, Units)],
    seats: &[RawSeat],
    cashouts: &[CashoutEntry],
    ranks_opt: Option<&[Option<u32>]>,
    is_rit: bool,
    has_multi_board: bool,
    splash_dropped_units: Units,
    bb_units: Units,
) -> Result<(bool, i128, i128, i128), QuarantineReason> {
    let cashed_out_seat: Vec<bool> = (0..seats.len())
        .map(|i| cashouts.iter().any(|c| c.seat_idx == Some(i) && c.payout > 0))
        .collect();
    let mut entitled_masks = vec![0u32; exact_layers.len()];
    let mut layer_winners_co = vec![false; exact_layers.len()];
    let mut seat_won_cashed_out_layer = vec![false; seats.len()];
    let mut winner_cashed_out_pot_i: i128 = 0;

    for (k, layer) in exact_layers.iter().enumerate() {
        if layer.gross_units <= 0 {
            continue;
        }
        let elig: Vec<usize> = (0..seats.len())
            .filter(|&i| i < 32 && (layer.eligible_mask & (1u32 << i)) != 0)
            .collect();
        if elig.is_empty() {
            continue;
        }
        let max_rk_opt = ranks_opt.and_then(|ranks| {
            elig.iter()
                .filter_map(|&i| ranks.get(i).copied().flatten())
                .max()
        });
        let mut entitled_mask = 0u32;
        if let (Some(ranks), Some(max_rk)) = (ranks_opt, max_rk_opt) {
            for &i in &elig {
                match ranks.get(i).copied().flatten() {
                    Some(rk) if rk < max_rk => {}
                    _ => entitled_mask |= 1u32 << i,
                }
            }
        } else {
            entitled_mask = layer.eligible_mask;
        }
        entitled_masks[k] = entitled_mask;

        let winners_co = if let (Some(ranks), Some(max_rk)) = (ranks_opt, max_rk_opt) {
            elig.iter().all(|&i| match ranks.get(i).copied().flatten() {
                Some(rk) if rk == max_rk => cashed_out_seat[i],
                Some(_) => true,
                None => seats[i].mucked_hand || cashed_out_seat[i],
            })
        } else {
            elig.iter()
                .all(|&i| seats[i].mucked_hand || cashed_out_seat[i])
        };
        layer_winners_co[k] = winners_co;
        if winners_co {
            winner_cashed_out_pot_i += layer.gross_units as i128;
            for &i in &elig {
                if cashed_out_seat[i] && (entitled_mask & (1u32 << i)) != 0 {
                    seat_won_cashed_out_layer[i] = true;
                }
            }
        }
    }

    let validate_single_board_collects =
        !cashouts.is_empty() && !is_rit && !has_multi_board && !exact_layers.is_empty();
    let mut layer_collected = vec![false; exact_layers.len()];
    if validate_single_board_collects {
        let mut explicit_bucket_sum = vec![0i128; exact_layers.len()];
        for &(bidx, bucket, sidx, amt) in seat_collects {
            if amt <= 0 {
                continue;
            }
            if bidx != 0 {
                return Err(QuarantineReason::ChipImbalance {
                    imbalance_units: amt.max(1),
                    bb_units,
                });
            }
            match bucket {
                CollectPotBucket::Main => {
                    if exact_layers[0].gross_units <= 0
                        || sidx >= 32
                        || (entitled_masks[0] & (1u32 << sidx)) == 0
                        || layer_winners_co[0]
                    {
                        return Err(QuarantineReason::ChipImbalance {
                            imbalance_units: amt.max(1),
                            bb_units,
                        });
                    }
                    explicit_bucket_sum[0] += amt as i128;
                    layer_collected[0] = true;
                }
                CollectPotBucket::Side(n) => {
                    let k = n as usize;
                    if n == 0
                        || k >= exact_layers.len()
                        || exact_layers[k].gross_units <= 0
                        || sidx >= 32
                        || (entitled_masks[k] & (1u32 << sidx)) == 0
                        || layer_winners_co[k]
                    {
                        return Err(QuarantineReason::ChipImbalance {
                            imbalance_units: amt.max(1),
                            bb_units,
                        });
                    }
                    explicit_bucket_sum[k] += amt as i128;
                    layer_collected[k] = true;
                }
                CollectPotBucket::Untagged => {
                    let mut matched_any = false;
                    for (k, layer) in exact_layers.iter().enumerate() {
                        if layer.gross_units > 0
                            && sidx < 32
                            && (entitled_masks[k] & (1u32 << sidx)) != 0
                            && !layer_winners_co[k]
                        {
                            layer_collected[k] = true;
                            matched_any = true;
                        }
                    }
                    if !matched_any {
                        return Err(QuarantineReason::ChipImbalance {
                            imbalance_units: amt.max(1),
                            bb_units,
                        });
                    }
                }
            }
        }
        for (k, &sum_k) in explicit_bucket_sum.iter().enumerate() {
            if sum_k <= 0 {
                continue;
            }
            let cap = (exact_layers[k].gross_units as i128)
                + (if k == 0 {
                    splash_dropped_units.max(0) as i128
                } else {
                    0
                })
                + 150;
            if sum_k > cap {
                return Err(QuarantineReason::ChipImbalance {
                    imbalance_units: (sum_k - cap).clamp(1, i64::MAX as i128) as Units,
                    bb_units,
                });
            }
        }
    }

    let mut all_layers_covered = true;
    for (k, layer) in exact_layers.iter().enumerate() {
        if layer.gross_units <= 0 {
            continue;
        }
        let has_elig = (0..seats.len()).any(|i| i < 32 && (layer.eligible_mask & (1u32 << i)) != 0);
        if !has_elig || layer_winners_co[k] {
            continue;
        }
        let covered = if validate_single_board_collects {
            layer_collected[k]
        } else {
            (0..seats.len()).any(|i| {
                i < 32
                    && (layer.eligible_mask & (1u32 << i)) != 0
                    && collected_by_seat.get(i).copied().unwrap_or(0) > 0
            })
        };
        if !covered {
            all_layers_covered = false;
            break;
        }
    }

    let mut non_winner_co_payout_i: i128 = 0;
    let mut non_winner_co_fee_i: i128 = 0;
    for c in cashouts {
        if let Some(sidx) = c.seat_idx {
            if sidx < seat_won_cashed_out_layer.len() && !seat_won_cashed_out_layer[sidx] {
                non_winner_co_payout_i = non_winner_co_payout_i
                    .checked_add(c.payout.max(0) as i128)
                    .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
                non_winner_co_fee_i = non_winner_co_fee_i
                    .checked_add(c.fee.max(0) as i128)
                    .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
            }
        }
    }

    Ok((
        all_layers_covered,
        winner_cashed_out_pot_i,
        non_winner_co_payout_i,
        non_winner_co_fee_i,
    ))
}

/// Reconciles explicit cashout payouts, risk payments, and fees strictly against available pot exposure.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_executed_cashouts(
    seats: &[RawSeat],
    events: &mut Vec<RawEvent>,
    cashouts: &[CashoutEntry],
    had_allin: bool,
    total_collected_i: i128,
    pot_after_fees_i: i128,
    splash_dropped_units: Units,
    base_net_pot_i: i128,
    reported_pot_opt: Option<Units>,
    bb_units: Units,
    saw_zero_collect: bool,
    all_layers_covered: bool,
    winner_cashed_out_pot_i: i128,
    non_winner_co_payout_i: i128,
    non_winner_co_fee_i: i128,
) -> Result<Units, QuarantineReason> {
    if cashouts.is_empty() {
        return Ok(0);
    }

    let max_pot_i = pot_after_fees_i + (splash_dropped_units.max(0) as i128);
    let remaining_gap_i = max_pot_i - total_collected_i;
    let bound_hi_i = max_pot_i.max(0) + 150;

    let explicit_payout_i: i128 = cashouts
        .iter()
        .try_fold(0i128, |acc, c| acc.checked_add(c.payout.max(0) as i128))
        .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
    let actor_payout_i: i128 = cashouts
        .iter()
        .filter(|c| c.seat_idx.is_some() && c.payout > 0)
        .try_fold(0i128, |acc, c| acc.checked_add(c.payout as i128))
        .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
    let explicit_fee_sum_i: i128 = cashouts
        .iter()
        .try_fold(0i128, |acc, c| acc.checked_add(c.fee.max(0) as i128))
        .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
    let explicit_risk_sum_i: i128 = cashouts
        .iter()
        .try_fold(0i128, |acc, c| acc.checked_add(c.risk.max(0) as i128))
        .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
    if explicit_payout_i < 0
        || explicit_payout_i > i64::MAX as i128
        || actor_payout_i < 0
        || actor_payout_i > i64::MAX as i128
        || explicit_fee_sum_i < 0
        || explicit_fee_sum_i > i64::MAX as i128
        || explicit_risk_sum_i < 0
        || explicit_risk_sum_i > i64::MAX as i128
    {
        return Err(QuarantineReason::ParseError("monetary sum overflow".to_string()));
    }

    if explicit_payout_i > bound_hi_i
        || explicit_payout_i
            .checked_add(explicit_fee_sum_i)
            .is_none_or(|sum| sum > bound_hi_i)
        || explicit_risk_sum_i > bound_hi_i
    {
        let imb = (explicit_payout_i + explicit_fee_sum_i)
            .max(explicit_risk_sum_i)
            .saturating_sub(bound_hi_i)
            .clamp(1, i64::MAX as i128) as Units;
        return Err(QuarantineReason::ChipImbalance {
            imbalance_units: imb,
            bb_units,
        });
    }

    if explicit_payout_i == 0 {
        return Ok(explicit_fee_sum_i as Units);
    }

    let any_explicit_fee = cashouts.iter().any(|c| c.has_explicit_fee);
    let has_actor_payout = cashouts.iter().any(|c| c.seat_idx.is_some() && c.payout > 0);
    if !has_actor_payout {
        let standalone_tol = if any_explicit_fee { 0 } else { 150 };
        if !(had_allin
            && total_collected_i > 0
            && remaining_gap_i > 100
            && remaining_gap_i < max_pot_i)
            || (remaining_gap_i - explicit_payout_i - explicit_fee_sum_i).abs() > standalone_tol
        {
            return Err(QuarantineReason::ChipImbalance {
                imbalance_units: (remaining_gap_i - explicit_payout_i - explicit_fee_sum_i)
                    .abs()
                    .clamp(1, i64::MAX as i128) as Units,
                bb_units,
            });
        }
        if let Some(reported) = reported_pot_opt {
            let pot_check_i =
                (base_net_pot_i + (splash_dropped_units.max(0) as i128) - (reported as i128)).abs();
            if pot_check_i > 150 {
                return Err(QuarantineReason::ChipImbalance {
                    imbalance_units: pot_check_i.clamp(1, i64::MAX as i128) as Units,
                    bb_units,
                });
            }
        }
    }

    let delta_i = remaining_gap_i - actor_payout_i;
    let total_declared_cashout_i = explicit_payout_i
        .checked_add(explicit_fee_sum_i)
        .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
    let fee_cap_i = if remaining_gap_i <= 0 {
        explicit_payout_i / 5 + 100
    } else {
        explicit_payout_i
    };
    if has_actor_payout && remaining_gap_i > 0 {
        let mut layer_deficit_i: i128 = 0;
        if !all_layers_covered {
            layer_deficit_i = (remaining_gap_i - total_declared_cashout_i).abs().max(1);
        } else if remaining_gap_i > winner_cashed_out_pot_i + 150 {
            let max_losers_gap = if winner_cashed_out_pot_i == 0 {
                if any_explicit_fee || explicit_fee_sum_i > 0 {
                    actor_payout_i + explicit_fee_sum_i
                } else {
                    actor_payout_i + (actor_payout_i / 5 + 100)
                }
            } else {
                let non_winner_fee_slack = if any_explicit_fee || non_winner_co_fee_i > 0 {
                    non_winner_co_fee_i
                } else if non_winner_co_payout_i > 0 {
                    non_winner_co_payout_i / 5 + 100
                } else {
                    0
                };
                winner_cashed_out_pot_i + non_winner_co_payout_i + non_winner_fee_slack + 150
            };
            if remaining_gap_i > max_losers_gap {
                layer_deficit_i = remaining_gap_i - max_losers_gap;
            }
        }
        if layer_deficit_i > 0 {
            return Err(QuarantineReason::ChipImbalance {
                imbalance_units: layer_deficit_i.clamp(1, i64::MAX as i128) as Units,
                bb_units,
            });
        }
        if saw_zero_collect
            && ((any_explicit_fee || explicit_fee_sum_i > 0) && delta_i != explicit_fee_sum_i
                || (!any_explicit_fee && explicit_fee_sum_i == 0 && delta_i > fee_cap_i))
        {
            return Err(QuarantineReason::ChipImbalance {
                imbalance_units: (delta_i - explicit_fee_sum_i).abs().clamp(1, i64::MAX as i128)
                    as Units,
                bb_units,
            });
        }
    }
    if any_explicit_fee || explicit_fee_sum_i > 0 {
        if explicit_fee_sum_i > fee_cap_i
            || (remaining_gap_i > 0
                && (total_declared_cashout_i > remaining_gap_i
                    || (winner_cashed_out_pot_i == 0
                        && total_collected_i > 0
                        && has_actor_payout
                        && delta_i != explicit_fee_sum_i)))
        {
            let imb = if explicit_fee_sum_i > fee_cap_i {
                explicit_fee_sum_i - fee_cap_i
            } else if total_declared_cashout_i > remaining_gap_i {
                total_declared_cashout_i - remaining_gap_i
            } else {
                (delta_i - explicit_fee_sum_i).abs()
            }
            .clamp(1, i64::MAX as i128) as Units;
            return Err(QuarantineReason::ChipImbalance {
                imbalance_units: imb,
                bb_units,
            });
        }
    }
    let exposure_ok = delta_i >= -explicit_payout_i - 150
        && delta_i <= bound_hi_i
        && delta_i >= i64::MIN as i128
        && delta_i <= i64::MAX as i128;
    if !exposure_ok {
        return Err(QuarantineReason::ChipImbalance {
            imbalance_units: delta_i.abs().clamp(1, i64::MAX as i128) as Units,
            bb_units,
        });
    }
    for c in cashouts {
        if let Some(sidx) = c.seat_idx {
            if c.payout > 0 {
                events.push(RawEvent::simple(
                    seats[sidx].seat_no,
                    Street::Showdown,
                    ActionKind::CashOut,
                    c.payout,
                ));
            }
        }
    }
    Ok(delta_i as Units)
}

/// Convert `UNIT_SCALE` sanity helper (unused warning guard if needed).
#[allow(dead_code)]
pub const ONE_UNIT: Units = UNIT_SCALE;
