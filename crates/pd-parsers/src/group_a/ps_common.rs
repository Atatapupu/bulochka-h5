//! Shared parsing helpers for PokerStars-derived hand histories (PokerStars, Zoom, ClawPoker,
//! GGPoker PokerCraft/H2N4/H2N3, and CoinPoker native/H2N4/H2N3).

use chrono::{NaiveDate, NaiveTime};
use pd_model::pot_layers::{
    check_joint_payout_feasibility_with_currency, compute_exact_pot_layers, eval_nlh_7,
    DeclaredPotBreakdown, ExactPotLayer,
};
pub use pd_model::pot_layers::{parse_summary_pot_line_strict, SummaryPotLine};
use pd_model::{
    parse_units, ActionKind, BoardSet, Card, Currency, GameFormat, GameType, HoleCards,
    QuarantineReason, RawEvent, RawSeat, Street, Units, UNIT_SCALE,
};

/// Zero-allocation ASCII case-insensitive substring match (`needle_lower` must be lowercase ASCII).
#[inline]
pub fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    let hb = haystack.as_bytes();
    let nl = needle_lower.len();
    if nl == 0 || hb.len() < nl {
        return false;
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
                return true;
            }
        }
        i += 1;
    }
    false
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
        pd_model::Room::PokerStars,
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

    // Find the LAST " in chips" occurrence and walk back to its opening " ("
    let in_chips_pos = after_colon.rfind(" in chips")?;
    let paren_open = after_colon[..in_chips_pos].rfind(" (")?;
    // Exact player name (DO NOT trim — PokerStars allows leading/trailing spaces like " LeadSpace1"!)
    let player_name = after_colon[..paren_open].to_owned();
    if player_name.is_empty() {
        return None;
    }

    let stack_str = &after_colon[paren_open + 2..in_chips_pos];
    let starting_stack = parse_units(stack_str)?;

    let after_chips = &after_colon[in_chips_pos + " in chips".len()..];
    let mut bounty: Units = 0;
    if let Some(close_paren) = after_chips.find(')') {
        let inside = &after_chips[..close_paren];
        if inside.contains("bounty") {
            if let Some(comma) = inside.find(',') {
                let b_part = inside[comma + 1..].replace("bounty", "");
                if let Some(bu) = parse_units(b_part.trim()) {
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
pub fn classify_collect_pot_bucket(rest: &str) -> CollectPotBucket {
    let low = rest.to_ascii_lowercase();
    if let Some(idx) = low.find("side pot") {
        let after = &low[idx + "side pot".len()..];
        let trimmed = after.trim_start_matches(|c: char| matches!(c, '-' | '(' | ' '));
        let num_str: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
        let pot_idx = num_str.parse::<u8>().ok().filter(|&n| n > 0).unwrap_or(1);
        CollectPotBucket::Side(pot_idx)
    } else if low.contains("main pot") {
        CollectPotBucket::Main
    } else {
        CollectPotBucket::Untagged
    }
}

pub fn record_collect_bucket(
    buckets: &mut Vec<((u8, CollectPotBucket), Units, u32)>,
    bidx: u8,
    bucket: CollectPotBucket,
    amt: Units,
    seat_idx: usize,
) {
    let seat_bit = if seat_idx < 32 { 1u32 << (seat_idx as u32) } else { 0 };
    if let Some((_, sum, mask)) = buckets.iter_mut().find(|(k, _, _)| *k == (bidx, bucket)) {
        *sum += amt;
        *mask |= seat_bit;
    } else {
        buckets.push(((bidx, bucket), amt, seat_bit));
    }
}

/// Build exact structural pot layers and per-seat collected amounts (indexed by original `seats` slice).
pub fn build_exact_layers_and_collected(
    seats: &[RawSeat],
    events: &[RawEvent],
    total_put: &[Units],
) -> (Vec<ExactPotLayer>, Vec<Units>) {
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
            ActionKind::PostAnte => ante_in[idx] += ev.amount.max(0),
            ActionKind::PostDead => dead_blind_in[idx] += ev.amount.max(0),
            ActionKind::UncalledReturn => returned[idx] += ev.amount.max(0),
            ActionKind::Fold => folded_mask |= 1u32 << idx,
            ActionKind::Collect => collected[idx] += ev.amount.max(0),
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
    (layers, collected)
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
    if let Some(err_msg) = summary_pot.first_error() {
        return Err(pd_model::QuarantineReason::ParseError(err_msg));
    }
    let reported_pot = summary_pot.total_pot.as_ref();
    let declared_main_pot = summary_pot.main_pot;
    let declared_side_pots = &summary_pot.side_pots;
    let fees = rake_units + splash_fee_units + jackpot_units;

    let has_explicit_same_pot_split = collect_buckets
        .iter()
        .any(|&((_, b), _, mask)| !matches!(b, CollectPotBucket::Untagged) && mask.count_ones() >= 2);
    let mut joint_split = false;

    if !is_rit && !extra_boards_present {
        let mut has_untagged = false;
        let mut main_collected: Units = 0;
        let mut main_mask: u32 = 0;
        let mut side_collected: Units = 0;
        let mut side_mask: u32 = 0;
        let mut any_side_split = false;
        let mut used_single_layer_side1_fallback = false;

        for &((bidx, bucket), amt, mask) in collect_buckets {
            if bidx != 0 {
                continue;
            }
            match bucket {
                CollectPotBucket::Untagged => {
                    has_untagged = true;
                }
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
                    if amt > exact_layers[0].gross_units + splash_dropped_units + m_tol {
                        return Err(pd_model::QuarantineReason::ChipImbalance {
                            imbalance_units: amt - exact_layers[0].gross_units,
                            bb_units,
                        });
                    }
                    main_collected += amt;
                    main_mask |= mask;
                }
                CollectPotBucket::Side(k) => {
                    if !declared_side_pots.is_empty()
                        && (k == 0 || (k as usize) > declared_side_pots.len())
                    {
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
                            side_collected += amt;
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
                    if amt > layer.gross_units + k_tol {
                        return Err(pd_model::QuarantineReason::ChipImbalance {
                            imbalance_units: amt - layer.gross_units,
                            bb_units,
                        });
                    }
                    if let Some(&declared_k) =
                        k.checked_sub(1).and_then(|idx| declared_side_pots.get(idx as usize))
                    {
                        if amt > declared_k + k_tol {
                            return Err(pd_model::QuarantineReason::ChipImbalance {
                                imbalance_units: amt - declared_k,
                                bb_units,
                            });
                        }
                    }
                    side_collected += amt;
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
            if main_collected + side_collected
                > exact_layers[0].gross_units + splash_dropped_units + combined_tol
            {
                return Err(pd_model::QuarantineReason::ChipImbalance {
                    imbalance_units: main_collected + side_collected - exact_layers[0].gross_units,
                    bb_units,
                });
            }
        }

        if !has_untagged {
            if let Some(mp) = declared_main_pot {
                let main_tol = if (main_mask.count_ones() >= 2 && fees > 0) || splash_dropped_units > 0 {
                    chip_tolerance
                } else {
                    0
                };
                if main_collected > mp + splash_dropped_units + main_tol {
                    return Err(pd_model::QuarantineReason::ChipImbalance {
                        imbalance_units: main_collected - mp,
                        bb_units,
                    });
                }
                if !declared_side_pots.is_empty() {
                    let declared_side_sum: Units = declared_side_pots.iter().sum();
                    let side_tol = if any_side_split && fees > 0 { chip_tolerance } else { 0 };
                    if side_collected > declared_side_sum + side_tol {
                        return Err(pd_model::QuarantineReason::ChipImbalance {
                            imbalance_units: side_collected - declared_side_sum,
                            bb_units,
                        });
                    }
                }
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

        joint_split = check_joint_payout_feasibility_with_currency(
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
            nlh_showdown_ranks,
        )
        .map_err(|excess| pd_model::QuarantineReason::ChipImbalance {
            imbalance_units: excess,
            bb_units,
        })?;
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
    let actual_gross = base_net_pot + splash_dropped_units;
    if let Some(Ok(reported_ref)) = reported_pot {
        let reported = *reported_ref;
        if (actual_gross - reported).abs() > chip_tol
            && (splash_dropped_units == 0 || (base_net_pot - reported).abs() > chip_tol)
        {
            return Err(pd_model::QuarantineReason::ChipImbalance {
                imbalance_units: reported - actual_gross,
                bb_units,
            });
        }
        if !is_rit && !extra_boards_present {
            if let Some(mp) = declared_main_pot {
                if !declared_side_pots.is_empty() {
                    let parts_sum = mp + declared_side_pots.iter().sum::<Units>();
                    if (reported - parts_sum).abs() > chip_tol
                        && (reported - fees - parts_sum).abs() > chip_tol
                    {
                        return Err(pd_model::QuarantineReason::ChipImbalance {
                            imbalance_units: parts_sum - reported,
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

/// Convert `UNIT_SCALE` sanity helper (unused warning guard if needed).
#[allow(dead_code)]
pub const ONE_UNIT: Units = UNIT_SCALE;
