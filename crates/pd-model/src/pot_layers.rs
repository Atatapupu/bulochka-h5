use crate::card::Card;
use crate::room::{parse_units, Units};
use std::collections::BTreeMap;

/// ASCII case-insensitive substring byte-index search safe for multi-byte UTF-8 text.
#[inline]
pub fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return Some(0);
    }
    if h.len() < n.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

#[inline]
fn starts_with_ascii_ci(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Strictly parsed PokerStars/GGPoker/Poker888 summary pot line:
/// `"Total pot X [Main pot Y] [Side pot(-1| 1) Z...] | Rake R | Splash fee S | Jackpot J"`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SummaryPotLine {
    pub total_pot: Option<Result<Units, String>>,
    pub main_pot: Option<Units>,
    pub main_pot_error: Option<String>,
    pub side_pots: Vec<Units>,
    pub side_pots_error: Option<String>,
    pub fee_error: Option<String>,
    pub negative_rake_error: Option<String>,
    pub has_explicit_rake: bool,
    pub rake: Units,
    pub splash_fee: Units,
    pub jackpot: Units,
}

impl SummaryPotLine {
    /// Returns any explicit syntax/index error discovered on the summary pot line.
    pub fn first_error(&self) -> Option<String> {
        if let Some(Err(ref bad)) = self.total_pot {
            return Some(format!("invalid Total pot amount `{bad}`"));
        }
        if let Some(ref err) = self.main_pot_error {
            return Some(err.clone());
        }
        if let Some(ref err) = self.side_pots_error {
            return Some(err.clone());
        }
        if let Some(ref err) = self.fee_error {
            return Some(err.clone());
        }
        self.negative_rake_error.clone()
    }
}

pub fn normalize_summary_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for c in s.chars() {
        if c == '\r' || c == '\n' {
            out.push('\n');
            prev_space = false;
        } else if c.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    out
}

#[inline]
fn strip_kw_ci<'a>(s: &'a str, kw_lower: &str) -> Option<&'a str> {
    let kb = kw_lower.as_bytes();
    let prefix = s.as_bytes().get(..kb.len())?;
    if !prefix.eq_ignore_ascii_case(kb) {
        return None;
    }
    let rest = &s[kb.len()..];
    if rest.is_empty() {
        Some("")
    } else if let Some(after_colon) = rest.strip_prefix(':') {
        Some(after_colon.trim_start())
    } else if rest.starts_with(' ') {
        Some(rest.trim_start())
    } else if kw_lower == "no rake" && rest.starts_with(['.', ',', ';']) {
        Some(rest[1..].trim_start())
    } else {
        None
    }
}

/// Returns `true` when `line` inside `*** SUMMARY ***` is a summary monetary declaration line
/// (`Total pot ...`, `Main pot ...`, `Side pot...`, `Rake ...`, `No rake`, `Splash fee ...`, `Jackpot ...`, etc.).
pub fn is_summary_monetary_line(line: &str) -> bool {
    let norm = normalize_summary_ws(line);
    let l = norm.trim().trim_start_matches('|').trim();
    strip_kw_ci(l, "total pot").is_some()
        || strip_kw_ci(l, "main pot").is_some()
        || starts_with_ascii_ci(l, "side pot")
        || strip_kw_ci(l, "rake").is_some()
        || strip_kw_ci(l, "no rake").is_some()
        || strip_kw_ci(l, "splash fee").is_some()
        || strip_kw_ci(l, "jackpot").is_some()
        || strip_kw_ci(l, "jp").is_some()
        || strip_kw_ci(l, "bingo").is_some()
        || strip_kw_ci(l, "fortune").is_some()
        || strip_kw_ci(l, "tax").is_some()
}

/// Shared predicate checking whether CoinPoker's negative summary `Rake` represents a valid
/// HisHands-recovered splash drop rather than a malformed or conflicting fee declaration.
pub fn is_recovered_coinpoker_negative_rake(
    room: crate::Room,
    splash_dropped_units: Units,
    rake_units: Units,
    sp: &SummaryPotLine,
) -> bool {
    room == crate::Room::CoinPoker
        && splash_dropped_units > 0
        && rake_units >= 0
        && sp.rake < 0
        && sp.total_pot.as_ref().is_none_or(Result::is_ok)
        && sp.main_pot_error.is_none()
        && sp.side_pots_error.is_none()
        && sp.fee_error.is_none()
        && sp.negative_rake_error.is_some()
}

fn find_inline_kw_ci(
    s: &str,
    kw_lower: &str,
    exclude_no_prefix: bool,
) -> Option<(usize, usize)> {
    let is_no_before = |before_raw: &str| -> bool {
        let bb = before_raw.trim_end().as_bytes();
        bb.len() >= 2
            && bb[bb.len() - 2..].eq_ignore_ascii_case(b"no")
            && (bb.len() == 2 || !bb[bb.len() - 3].is_ascii_alphanumeric())
    };
    let mut pos = 0usize;
    while let Some(rel) = find_ascii_ci(&s[pos..], kw_lower) {
        let abs = pos + rel;
        let kw_end = abs + kw_lower.len();
        let prev_ok = abs == 0
            || (!s.as_bytes()[abs - 1].is_ascii_alphanumeric()
                && !matches!(s.as_bytes()[abs - 1], b'-' | b'_'));
        let next_b = s.as_bytes().get(kw_end).copied();
        let boundary_ok = match next_b {
            None => true,
            Some(b' ') | Some(b':') | Some(b'=') => true,
            Some(b'.') | Some(b',') | Some(b';') if kw_lower == "no rake" => true,
            Some(_) => false,
        };
        if prev_ok && boundary_ok && (!exclude_no_prefix || !is_no_before(&s[..abs])) {
            let arg_start = if matches!(
                next_b,
                Some(b':') | Some(b'=') | Some(b' ') | Some(b'.') | Some(b',') | Some(b';')
            ) {
                kw_end + 1
            } else {
                kw_end
            };
            return Some((abs, arg_start));
        }
        pos = kw_end;
    }
    None
}

fn find_inline_fee_keyword(rest: &str) -> Option<&'static str> {
    let norm_owned = normalize_summary_ws(rest);
    let r = norm_owned.as_str().trim_end();
    for (kw, exclude_no, name) in [
        ("no rake", false, "No rake"),
        ("rake", true, "Rake"),
        ("splash fee", false, "Splash fee"),
        ("jackpot", false, "Jackpot"),
        ("jp", false, "JP"),
        ("bingo", false, "Bingo"),
        ("fortune", false, "Fortune"),
        ("tax", false, "Tax"),
    ] {
        if find_inline_kw_ci(r, kw, exclude_no).is_some() {
            return Some(name);
        }
    }
    None
}

fn take_leading_amount(words: &mut std::str::SplitWhitespace<'_>) -> Option<Units> {
    let delimiters = ['(', ')', ',', '|', ']'];
    let first = words.next()?.trim_matches(delimiters);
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

#[inline]
fn parse_leading_units_local(s: &str) -> Option<Units> {
    take_leading_amount(&mut s.split_whitespace())
}

#[inline]
fn first_token_for_error(s: &str) -> String {
    s.split_whitespace().next().unwrap_or("").to_string()
}

#[inline]
fn is_pot_keyword_token(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| matches!(c, '|' | ',' | '(' | ')' | '[' | ']' | ':'));
    t.eq_ignore_ascii_case("side")
        || t.eq_ignore_ascii_case("main")
        || t.eq_ignore_ascii_case("total")
        || t.eq_ignore_ascii_case("rake")
        || t.eq_ignore_ascii_case("splash")
        || t.eq_ignore_ascii_case("jackpot")
        || t.eq_ignore_ascii_case("bingo")
        || t.eq_ignore_ascii_case("fortune")
        || t.eq_ignore_ascii_case("tax")
}

#[inline]
fn record_side_pot_entry(
    side_map: &mut BTreeMap<u8, Units>,
    next_seq: &mut u8,
    explicit_idx: Option<u8>,
    amt: Units,
    side_err: &mut Option<String>,
) {
    if side_err.is_some() {
        return;
    }
    if amt < 0 {
        *side_err = Some(format!("negative Side pot amount ({amt} units)"));
        return;
    }
    match explicit_idx {
        Some(0) => {
            *side_err = Some("invalid Side pot index 0".to_string());
        }
        Some(k) => {
            if side_map.contains_key(&k) {
                *side_err = Some(format!("duplicate Side pot index {k}"));
            } else {
                side_map.insert(k, amt);
            }
        }
        None => {
            let k = *next_seq;
            *next_seq = next_seq.saturating_add(1);
            if side_map.contains_key(&k) {
                *side_err = Some(format!("conflicting mixed/indexed Side pot {k}"));
            } else {
                side_map.insert(k, amt);
            }
        }
    }
}

fn scan_side_pots_in_fragment(
    frag: &str,
    side_map: &mut BTreeMap<u8, Units>,
    next_seq: &mut u8,
    side_err: &mut Option<String>,
) {
    let mut cursor = 0usize;
    while let Some(rel) = find_ascii_ci(&frag[cursor..], "side pot") {
        let after_start = cursor + rel + "side pot".len();
        cursor = after_start;
        let Some(after) = frag.get(after_start..) else {
            break;
        };

        // Case 1: `Side pot-N ...`, `Side pot(N) ...`, or `Side pot (N) ...` (e.g. WPN `Side pot (1) 23600`).
        // Keep hyphen index tight (no space before `-`) so malformed `Side pot -100` still hits Case 2.
        let after_ws = after.trim_start();
        let has_paren_idx = after_ws.starts_with('(');
        let has_hyphen_idx = after.starts_with('-');
        if has_paren_idx || has_hyphen_idx {
            let src = if has_paren_idx { after_ws } else { after };
            let delim_open = src.as_bytes()[0];
            let rest_delim = &src[1..];
            let digit_len = rest_delim
                .bytes()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if digit_len == 0 {
                if side_err.is_none() {
                    *side_err = Some(format!(
                        "invalid Side pot index near `{}`",
                        first_token_for_error(after)
                    ));
                }
                continue;
            }
            let idx = rest_delim[..digit_len].parse::<u8>().unwrap_or(0);
            let mut rem = &rest_delim[digit_len..];
            if delim_open == b'(' {
                rem = rem.strip_prefix(')').unwrap_or(rem);
            }
            rem = rem.trim_start_matches(':').trim_start();
            let mut words = rem.split_whitespace();
            if let Some(amt) = take_leading_amount(&mut words) {
                record_side_pot_entry(side_map, next_seq, Some(idx), amt, side_err);
            } else if side_err.is_none() {
                let bad = first_token_for_error(rem);
                *side_err = Some(if bad.is_empty() {
                    format!("missing amount for Side pot {idx}")
                } else {
                    format!("invalid Side pot amount `{bad}`")
                });
            }
            continue;
        }

        // Case 2: `Side pot <N> <amt>` / `Side pot <N>: <amt>` / `Side pot <amt>`
        let trimmed = after.trim_start();
        let mut words = trimmed.split_whitespace();
        let Some(first) = words.next() else {
            if side_err.is_none() {
                *side_err = Some("missing Side pot amount".to_string());
            }
            continue;
        };
        let has_colon = first.ends_with(':');
        let clean_first = first.trim_end_matches(':');
        let is_single_digit_idx =
            clean_first.len() == 1 && matches!(clean_first.as_bytes()[0], b'0'..=b'9');
        let next_tok_after = words.clone().next();
        if is_single_digit_idx
            && (has_colon || next_tok_after.is_some_and(|nt| !is_pot_keyword_token(nt)))
        {
            let idx = clean_first.parse::<u8>().unwrap_or(0);
            if let Some(amt) = take_leading_amount(&mut words) {
                record_side_pot_entry(side_map, next_seq, Some(idx), amt, side_err);
            } else if side_err.is_none() {
                let bad = next_tok_after.unwrap_or("").to_string();
                *side_err = Some(if bad.is_empty() {
                    format!("missing amount for Side pot {idx}")
                } else {
                    format!("invalid Side pot amount `{bad}`")
                });
            }
        } else {
            let mut full_words = trimmed.split_whitespace();
            if let Some(amt) = take_leading_amount(&mut full_words) {
                record_side_pot_entry(side_map, next_seq, None, amt, side_err);
            } else if side_err.is_none() {
                let bad = first_token_for_error(trimmed);
                *side_err = Some(format!("invalid Side pot amount `{bad}`"));
            }
        }
    }
}

fn scan_main_pot_in_fragment(frag: &str, out: &mut SummaryPotLine) {
    let mut cursor = 0usize;
    while let Some(rel) = find_ascii_ci(&frag[cursor..], "main pot") {
        let kw_end = cursor + rel + "main pot".len();
        cursor = kw_end;
        let next_b = frag.as_bytes().get(kw_end).copied();
        if !matches!(next_b, Some(b' ') | Some(b':')) {
            continue;
        }
        let Some(rest) = frag.get(kw_end + 1..) else {
            break;
        };
        let mut slice = rest.trim_start();
        if let Some(spos) = find_ascii_ci(slice, "side pot") {
            slice = &slice[..spos];
        }
        if out.main_pot.is_some() || out.main_pot_error.is_some() {
            if out.main_pot_error.is_none() {
                out.main_pot_error = Some("duplicate Main pot declaration".to_string());
            }
        } else if let Some(u) = parse_leading_units_local(slice) {
            if u < 0 {
                out.main_pot_error = Some(format!("negative Main pot amount ({u} units)"));
            } else {
                out.main_pot = Some(u);
            }
        } else {
            let bad = first_token_for_error(slice);
            out.main_pot_error = Some(format!("invalid Main pot amount `{bad}`"));
        }
    }
}

/// Strict parser for `"Total pot X [Main pot Y] [Side pot Z] | Rake R | ..."` summary lines.
/// Never stops early at `Rake`, checks every `|` / newline segment, validates explicit side-pot indices
/// (`1..=K` contiguous without duplicates), enforces singleton fee categories, and rejects malformed numbers.
pub fn parse_summary_pot_line_strict(line: &str) -> SummaryPotLine {
    let mut out = SummaryPotLine::default();
    let mut side_map: BTreeMap<u8, Units> = BTreeMap::new();
    let mut next_seq: u8 = 1;
    let mut saw_total_pot = false;
    let mut saw_rake = false;
    let mut saw_splash_fee = false;
    let mut saw_jackpot = false;
    let mut saw_bingo = false;
    let mut saw_fortune = false;
    let mut saw_tax = false;
    let mut jackpot_acc: i128 = 0;

    let check_fee_fragment = |label: &str,
                              rest: &str,
                              out: &mut SummaryPotLine,
                              side_map: &mut BTreeMap<u8, Units>,
                              next_seq: &mut u8|
     -> Option<Units> {
        if find_inline_kw_ci(rest, "total pot", false).is_some()
            && !matches!(out.total_pot, Some(Err(_)))
        {
            out.total_pot = Some(Err("duplicate inline Total pot declaration".to_string()));
        }
        if out.fee_error.is_none() {
            if let Some(extra_kw) = find_inline_fee_keyword(rest) {
                out.fee_error = Some(format!(
                    "duplicate inline fee declaration `{extra_kw}` in {label}"
                ));
            }
        }
        scan_main_pot_in_fragment(rest, out);
        scan_side_pots_in_fragment(rest, side_map, next_seq, &mut out.side_pots_error);
        match parse_leading_units_local(rest) {
            Some(u) if u < 0 => {
                if label == "Rake" {
                    if out.negative_rake_error.is_none() {
                        out.negative_rake_error =
                            Some(format!("negative {label} amount ({u} units)"));
                    }
                } else if out.fee_error.is_none() {
                    out.fee_error = Some(format!("negative {label} amount ({u} units)"));
                }
                Some(u)
            }
            Some(u) => Some(u),
            None => {
                if out.fee_error.is_none() {
                    out.fee_error = Some(format!(
                        "invalid {label} amount `{}`",
                        first_token_for_error(rest)
                    ));
                }
                None
            }
        }
    };

    let norm_line = normalize_summary_ws(line);
    for raw_part in norm_line.split(['|', '\r', '\n']) {
        let s = raw_part.trim();
        if s.is_empty() {
            continue;
        }
        if let Some(rest) = strip_kw_ci(s, "total pot") {
            if saw_total_pot {
                if !matches!(out.total_pot, Some(Err(_))) {
                    out.total_pot = Some(Err("duplicate Total pot declaration".to_string()));
                }
            } else {
                saw_total_pot = true;
                if find_inline_kw_ci(rest, "total pot", false).is_some() {
                    out.total_pot = Some(Err("duplicate inline Total pot declaration".to_string()));
                } else {
                    match parse_leading_units_local(rest) {
                        Some(tp) if tp < 0 => {
                            out.total_pot = Some(Err(format!("negative ({tp} units)")));
                        }
                        Some(tp) => {
                            out.total_pot = Some(Ok(tp));
                        }
                        None => {
                            out.total_pot = Some(Err(first_token_for_error(rest)));
                        }
                    }
                }
            }
            let pot_part = {
                let nr_hit = find_inline_kw_ci(rest, "no rake", false);
                let mut rk_hit = find_inline_kw_ci(rest, "rake", true);
                if rk_hit.is_none() && rest.eq_ignore_ascii_case("rake") {
                    rk_hit = Some((0, rest.len()));
                }
                if let (Some(_), Some(_)) = (nr_hit, rk_hit) {
                    if out.fee_error.is_none() {
                        out.fee_error = Some("duplicate Rake declaration".to_string());
                    }
                    rest
                } else if let Some((nr_pos, nr_end)) = nr_hit {
                    if saw_rake {
                        if out.fee_error.is_none() {
                            out.fee_error = Some("duplicate Rake declaration".to_string());
                        }
                    } else {
                        saw_rake = true;
                        out.has_explicit_rake = true;
                        out.rake = 0;
                        let after_nr = rest[nr_end..].trim_start();
                        if !after_nr.is_empty() {
                            if find_inline_kw_ci(after_nr, "total pot", false).is_some()
                                && !matches!(out.total_pot, Some(Err(_)))
                            {
                                out.total_pot = Some(Err(
                                    "unexpected inline Total pot declaration".to_string(),
                                ));
                            }
                            if out.fee_error.is_none()
                                && find_inline_fee_keyword(after_nr).is_some()
                            {
                                out.fee_error =
                                    Some("unexpected inline fee declaration".to_string());
                            }
                            scan_main_pot_in_fragment(after_nr, &mut out);
                            scan_side_pots_in_fragment(
                                after_nr,
                                &mut side_map,
                                &mut next_seq,
                                &mut out.side_pots_error,
                            );
                        }
                    }
                    &rest[..nr_pos]
                } else if let Some((rpos, r_arg_start)) = rk_hit {
                    let ppart = &rest[..rpos];
                    let rake_rest = rest[r_arg_start..].trim_start();
                    if saw_rake {
                        if out.fee_error.is_none() {
                            out.fee_error = Some("duplicate Rake declaration".to_string());
                        }
                    } else {
                        saw_rake = true;
                        out.has_explicit_rake = true;
                        if let Some(u) = check_fee_fragment(
                            "Rake",
                            rake_rest,
                            &mut out,
                            &mut side_map,
                            &mut next_seq,
                        ) {
                            out.rake = u;
                        }
                    }
                    ppart
                } else {
                    rest
                }
            };
            if out.fee_error.is_none() && find_inline_fee_keyword(pot_part).is_some() {
                out.fee_error = Some("unexpected inline fee declaration".to_string());
            }
            scan_main_pot_in_fragment(pot_part, &mut out);
            scan_side_pots_in_fragment(
                pot_part,
                &mut side_map,
                &mut next_seq,
                &mut out.side_pots_error,
            );
        } else if let Some(_rest) = strip_kw_ci(s, "main pot") {
            let pot_part = if let Some((nr_pos, nr_end)) = find_inline_kw_ci(s, "no rake", false) {
                if saw_rake {
                    if out.fee_error.is_none() {
                        out.fee_error = Some("duplicate Rake declaration".to_string());
                    }
                } else {
                    saw_rake = true;
                    out.has_explicit_rake = true;
                    out.rake = 0;
                    if out.fee_error.is_none() && find_inline_fee_keyword(&s[nr_end..]).is_some() {
                        out.fee_error = Some("unexpected inline fee declaration".to_string());
                    }
                }
                &s[..nr_pos]
            } else {
                s
            };
            if find_inline_kw_ci(s, "total pot", false).is_some()
                && !matches!(out.total_pot, Some(Err(_)))
            {
                out.total_pot = Some(Err("unexpected inline Total pot declaration".to_string()));
            }
            if out.fee_error.is_none() && find_inline_fee_keyword(pot_part).is_some() {
                out.fee_error = Some("unexpected inline fee declaration".to_string());
            }
            scan_main_pot_in_fragment(pot_part, &mut out);
            scan_side_pots_in_fragment(
                pot_part,
                &mut side_map,
                &mut next_seq,
                &mut out.side_pots_error,
            );
        } else if starts_with_ascii_ci(s, "side pot") {
            let pot_part = if let Some((nr_pos, nr_end)) = find_inline_kw_ci(s, "no rake", false) {
                if saw_rake {
                    if out.fee_error.is_none() {
                        out.fee_error = Some("duplicate Rake declaration".to_string());
                    }
                } else {
                    saw_rake = true;
                    out.has_explicit_rake = true;
                    out.rake = 0;
                    if out.fee_error.is_none() && find_inline_fee_keyword(&s[nr_end..]).is_some() {
                        out.fee_error = Some("unexpected inline fee declaration".to_string());
                    }
                }
                &s[..nr_pos]
            } else {
                s
            };
            if find_inline_kw_ci(s, "total pot", false).is_some()
                && !matches!(out.total_pot, Some(Err(_)))
            {
                out.total_pot = Some(Err("unexpected inline Total pot declaration".to_string()));
            }
            if out.fee_error.is_none() && find_inline_fee_keyword(pot_part).is_some() {
                out.fee_error = Some("unexpected inline fee declaration".to_string());
            }
            scan_main_pot_in_fragment(pot_part, &mut out);
            scan_side_pots_in_fragment(
                pot_part,
                &mut side_map,
                &mut next_seq,
                &mut out.side_pots_error,
            );
        } else if let Some(rest) = strip_kw_ci(s, "no rake") {
            if saw_rake {
                if out.fee_error.is_none() {
                    out.fee_error = Some("duplicate Rake declaration".to_string());
                }
            } else {
                saw_rake = true;
                out.has_explicit_rake = true;
                out.rake = 0;
                if !rest.is_empty() {
                    if find_inline_kw_ci(rest, "total pot", false).is_some()
                        && !matches!(out.total_pot, Some(Err(_)))
                    {
                        out.total_pot =
                            Some(Err("unexpected inline Total pot declaration".to_string()));
                    }
                    if out.fee_error.is_none() && find_inline_fee_keyword(rest).is_some() {
                        out.fee_error = Some("unexpected inline fee declaration".to_string());
                    }
                    scan_main_pot_in_fragment(rest, &mut out);
                    scan_side_pots_in_fragment(
                        rest,
                        &mut side_map,
                        &mut next_seq,
                        &mut out.side_pots_error,
                    );
                }
            }
        } else if let Some(rest) = strip_kw_ci(s, "rake") {
            if saw_rake {
                if out.fee_error.is_none() {
                    out.fee_error = Some("duplicate Rake declaration".to_string());
                }
            } else {
                saw_rake = true;
                out.has_explicit_rake = true;
                if let Some(u) = check_fee_fragment("Rake", rest, &mut out, &mut side_map, &mut next_seq) {
                    out.rake = u;
                }
            }
        } else if let Some(rest) = strip_kw_ci(s, "splash fee") {
            if saw_splash_fee {
                if out.fee_error.is_none() {
                    out.fee_error = Some("duplicate Splash fee declaration".to_string());
                }
            } else {
                saw_splash_fee = true;
                if let Some(u) =
                    check_fee_fragment("Splash fee", rest, &mut out, &mut side_map, &mut next_seq)
                {
                    out.splash_fee = u;
                }
            }
        } else if let Some((label, rest)) = strip_kw_ci(s, "jackpot")
            .map(|r| ("Jackpot", r))
            .or_else(|| strip_kw_ci(s, "jp").map(|r| ("JP", r)))
        {
            if saw_jackpot {
                if out.fee_error.is_none() {
                    out.fee_error = Some("duplicate Jackpot declaration".to_string());
                }
            } else {
                saw_jackpot = true;
                if let Some(u) = check_fee_fragment(label, rest, &mut out, &mut side_map, &mut next_seq) {
                    jackpot_acc += u as i128;
                }
            }
        } else if let Some(rest) = strip_kw_ci(s, "bingo") {
            if saw_bingo {
                if out.fee_error.is_none() {
                    out.fee_error = Some("duplicate Bingo declaration".to_string());
                }
            } else {
                saw_bingo = true;
                if let Some(u) =
                    check_fee_fragment("Bingo", rest, &mut out, &mut side_map, &mut next_seq)
                {
                    jackpot_acc += u as i128;
                }
            }
        } else if let Some(rest) = strip_kw_ci(s, "fortune") {
            if saw_fortune {
                if out.fee_error.is_none() {
                    out.fee_error = Some("duplicate Fortune declaration".to_string());
                }
            } else {
                saw_fortune = true;
                if let Some(u) =
                    check_fee_fragment("Fortune", rest, &mut out, &mut side_map, &mut next_seq)
                {
                    jackpot_acc += u as i128;
                }
            }
        } else if let Some(rest) = strip_kw_ci(s, "tax") {
            if saw_tax {
                if out.fee_error.is_none() {
                    out.fee_error = Some("duplicate Tax declaration".to_string());
                }
            } else {
                saw_tax = true;
                if let Some(u) = check_fee_fragment("Tax", rest, &mut out, &mut side_map, &mut next_seq) {
                    jackpot_acc += u as i128;
                }
            }
        } else {
            if find_inline_kw_ci(s, "total pot", false).is_some()
                && !matches!(out.total_pot, Some(Err(_)))
            {
                out.total_pot = Some(Err("unexpected inline Total pot declaration".to_string()));
            }
            if out.fee_error.is_none() && find_inline_fee_keyword(s).is_some() {
                out.fee_error = Some("unexpected inline fee declaration".to_string());
            }
            // Even inside unrecognized summary segments, scan for any inline Main/Side pot clauses.
            scan_main_pot_in_fragment(s, &mut out);
            scan_side_pots_in_fragment(s, &mut side_map, &mut next_seq, &mut out.side_pots_error);
        }
    }

    let total_fees_acc = (out.rake.max(0) as i128)
        + (out.splash_fee.max(0) as i128)
        + jackpot_acc.max(0);
    if jackpot_acc < 0
        || jackpot_acc > i64::MAX as i128
        || total_fees_acc > i64::MAX as i128
    {
        if out.fee_error.is_none() {
            out.fee_error = Some("aggregate fee overflow".to_string());
        }
    }
    out.jackpot = jackpot_acc.clamp(i64::MIN as i128, i64::MAX as i128) as Units;

    if out.side_pots_error.is_none() && !side_map.is_empty() {
        let mut expected_idx = 1u8;
        let mut ordered = Vec::with_capacity(side_map.len());
        for (&k, &v) in &side_map {
            if k != expected_idx {
                out.side_pots_error = Some(format!(
                    "non-contiguous Side pot index {k} (expected {expected_idx})"
                ));
                ordered.clear();
                break;
            }
            ordered.push(v);
            expected_idx = expected_idx.saturating_add(1);
        }
        out.side_pots = ordered;
    }
    out.has_explicit_rake = saw_rake;

    out
}

fn extract_clubgg_kv_units(line: &str, key: &str) -> Option<Units> {
    let pos = line.find(key)?;
    let after = line[pos + key.len()..].trim_start();
    let tok = after
        .split(|c: char| c.is_whitespace() || c == ',' || c == '|' || c == ')')
        .next()?;
    parse_units(tok)
}

/// Parses ClubGG `Pot Idx N - Pot:<gross> Rake:<r> [Bad Beat Jackpot fee:<b>]` summary lines
/// into net declared pot layers (`gross - rake - bbj`) for single-board multi-pot All-in EV.
pub fn parse_clubgg_declared_pots_from_raw_text(raw_text: &str) -> Option<SummaryPotLine> {
    if raw_text.is_empty() {
        return None;
    }
    let mut in_summary = false;
    let mut pots: BTreeMap<u8, (Units, Units, Units)> = BTreeMap::new();
    for raw_line in raw_text.lines() {
        let l = raw_line.trim();
        if l.starts_with("*** SUMMARY ***") {
            in_summary = true;
            continue;
        }
        if !in_summary || l.is_empty() {
            continue;
        }
        if l.contains("#1 Board")
            || l.contains("#2 Board")
            || l.contains("RIT-1")
            || l.contains("RIT-2")
            || l.contains("RIT-3")
        {
            return None;
        }
        if let Some(after_idx) = l.strip_prefix("Pot Idx ") {
            let pidx = after_idx
                .split_whitespace()
                .next()
                .and_then(|t| t.parse::<u8>().ok())?;
            let gross = extract_clubgg_kv_units(l, "Pot:")
                .or_else(|| extract_clubgg_kv_units(l, "Pot "))?;
            let rake = extract_clubgg_kv_units(l, "Rake:")
                .or_else(|| extract_clubgg_kv_units(l, "Rake "))
                .unwrap_or(0);
            let bbj = extract_clubgg_kv_units(l, "Bad Beat Jackpot fee:")
                .or_else(|| extract_clubgg_kv_units(l, "Bad Beat Jackpot fee "))
                .unwrap_or(0);
            if gross <= 0 || rake < 0 || bbj < 0 {
                return None;
            }
            if pots.insert(pidx, (gross, rake, bbj)).is_some() {
                return None;
            }
        }
    }
    if pots.len() < 2 {
        return None;
    }
    let mut nets = Vec::with_capacity(pots.len());
    let mut sum_gross: i128 = 0;
    let mut sum_rake: i128 = 0;
    let mut sum_bbj: i128 = 0;
    for (expected_idx, (&k, &(gross, rake, bbj))) in pots.iter().enumerate() {
        if k as usize != expected_idx {
            return None;
        }
        let net = (gross as i128) - (rake as i128) - (bbj as i128);
        if net < 0 {
            return None;
        }
        sum_gross += gross as i128;
        sum_rake += rake as i128;
        sum_bbj += bbj as i128;
        nets.push(net as Units);
    }
    Some(SummaryPotLine {
        total_pot: Some(Ok(sum_gross.clamp(0, i64::MAX as i128) as Units)),
        main_pot: Some(nets[0]),
        main_pot_error: None,
        side_pots: nets[1..].to_vec(),
        side_pots_error: None,
        fee_error: None,
        negative_rake_error: None,
        has_explicit_rake: sum_rake > 0,
        rake: sum_rake.clamp(0, i64::MAX as i128) as Units,
        splash_fee: 0,
        jackpot: sum_bbj.clamp(0, i64::MAX as i128) as Units,
    })
}

/// Finds all monetary lines under `*** SUMMARY ***` in raw text and parses them together strictly.
pub fn parse_declared_pots_from_raw_text(raw_text: &str) -> Option<SummaryPotLine> {
    if raw_text.is_empty() {
        return None;
    }
    let mut in_summary = false;
    let mut monetary_buf = String::new();
    for raw_line in raw_text.lines() {
        let l = raw_line.trim();
        if l.starts_with("*** SUMMARY ***") {
            in_summary = true;
            continue;
        }
        if !in_summary || l.is_empty() {
            continue;
        }
        if is_summary_monetary_line(l) {
            if !monetary_buf.is_empty() {
                monetary_buf.push('\n');
            }
            monetary_buf.push_str(l);
        }
    }
    if monetary_buf.is_empty() {
        None
    } else {
        Some(parse_summary_pot_line_strict(&monetary_buf))
    }
}

fn strip_collected_keyword_ws(after_name: &str) -> Option<&str> {
    let tail = if let Some(after_colon) = after_name.strip_prefix(':') {
        after_colon.trim_start()
    } else if after_name.starts_with(char::is_whitespace) {
        after_name.trim_start()
    } else {
        return None;
    };
    let rest = tail.strip_prefix("collected")?;
    if rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

pub fn parse_collect_side_pot_index(after_side_pot: &str) -> Result<u8, String> {
    let norm = normalize_summary_ws(after_side_pot);
    let t = norm.trim_start();
    if t.is_empty() || t.starts_with([';', '|', ')']) {
        return Ok(1);
    }
    if t.starts_with('.') || t.starts_with(',') {
        let rem = t[1..].trim_start();
        let word_end = rem
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(rem.len());
        let word = &rem[..word_end];
        let after_word = &rem[word_end..];
        let word_boundary = after_word.is_empty()
            || after_word
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace() || matches!(c, ';' | '|' | ')' | ',' | '.'));
        if rem.is_empty()
            || rem.starts_with(';')
            || rem.starts_with('|')
            || rem.starts_with(')')
            || (word_boundary
                && (word.eq_ignore_ascii_case("on")
                    || word.eq_ignore_ascii_case("from")
                    || word.eq_ignore_ascii_case("for")
                    || word.eq_ignore_ascii_case("in")
                    || word.eq_ignore_ascii_case("at")))
        {
            return Ok(1);
        }
        return Err(format!("invalid side pot qualifier `{t}`"));
    }
    if let Some(delim) = t.chars().next().filter(|c| matches!(c, '-' | '#' | '(' | ':')) {
        let rem = t[delim.len_utf8()..].trim_start();
        let raw_tok: String = rem
            .chars()
            .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | ';' | '|'))
            .collect();
        let tok = raw_tok.trim_end_matches(|c| matches!(c, '.' | ','));
        if tok.is_empty() || tok.starts_with('0') || !tok.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid side pot index `{raw_tok}`"));
        }
        let n = tok
            .parse::<u8>()
            .ok()
            .filter(|&v| v > 0)
            .ok_or_else(|| format!("invalid side pot index `{raw_tok}`"))?;
        return Ok(n);
    }
    let raw_tok: String = t
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | ';' | '|'))
        .collect();
    let tok = raw_tok.trim_end_matches(|c| matches!(c, '.' | ','));
    if tok.eq_ignore_ascii_case("on")
        || tok.eq_ignore_ascii_case("from")
        || tok.eq_ignore_ascii_case("for")
        || tok.eq_ignore_ascii_case("in")
        || tok.eq_ignore_ascii_case("at")
        || (tok.is_empty() && raw_tok.chars().all(|c| matches!(c, '.' | ',')))
    {
        return Ok(1);
    }
    if tok.starts_with('0') || !tok.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid side pot index `{raw_tok}`"));
    }
    tok.parse::<u8>()
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| format!("invalid side pot index `{raw_tok}`"))
}

/// Parse strict collect pot layer from a collect tail:
/// Word-bounded case-insensitive check for `"side pot"` or `"side-pot"`.
pub fn contains_side_pot_kw(s: &str) -> bool {
    let norm = normalize_summary_ws(s);
    let low = norm.to_ascii_lowercase();
    let bytes = low.as_bytes();
    let mut pos = 0usize;
    while pos < low.len() {
        let next = match (low[pos..].find("side pot"), low[pos..].find("side-pot")) {
            (Some(a), Some(b)) => Some(pos + a.min(b)),
            (Some(a), None) => Some(pos + a),
            (None, Some(b)) => Some(pos + b),
            (None, None) => None,
        };
        let Some(abs) = next else { break };
        let prev_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let after_kw = abs + 8;
        let next_ok = after_kw == low.len() || !bytes[after_kw].is_ascii_alphabetic();
        if prev_ok && next_ok {
            return true;
        }
        pos = after_kw;
    }
    false
}

/// Strict parser for `"collected X from [main pot|side pot(-k)]"` pot bucket qualifiers.
/// `Some(0)` = main pot, `Some(k >= 1)` = side pot-k, `None` = untagged pot.
/// Rejects malformed indices (`side pot-1.5`, `side pot-1,5`) and multiple/conflicting pot clauses.
pub fn parse_collect_pot_bucket_strict(rest: &str) -> Result<Option<usize>, String> {
    let norm = normalize_summary_ws(rest);
    let low = norm.to_ascii_lowercase();
    let bytes = low.as_bytes();
    let mut found: Option<Option<usize>> = None;
    let mut pos = 0usize;
    while pos < low.len() {
        let next_side = match (low[pos..].find("side pot"), low[pos..].find("side-pot")) {
            (Some(a), Some(b)) => Some((pos + a.min(b), true)),
            (Some(a), None) => Some((pos + a, true)),
            (None, Some(b)) => Some((pos + b, true)),
            (None, None) => None,
        };
        let next_main = match (low[pos..].find("main pot"), low[pos..].find("main-pot")) {
            (Some(a), Some(b)) => Some((pos + a.min(b), false)),
            (Some(a), None) => Some((pos + a, false)),
            (None, Some(b)) => Some((pos + b, false)),
            (None, None) => None,
        };
        let (abs, is_side) = match (next_side, next_main) {
            (Some(a), Some(b)) => {
                if a.0 <= b.0 {
                    a
                } else {
                    b
                }
            }
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let kw_len = 8; // "side pot" / "side-pot" / "main pot" / "main-pot"
        let prev_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let after_kw = abs + kw_len;
        let next_ok = if is_side {
            after_kw == low.len() || !bytes[after_kw].is_ascii_alphabetic()
        } else {
            if prev_ok
                && after_kw < low.len()
                && matches!(bytes[after_kw], b'-' | b'#' | b':' | b'(')
            {
                return Err("invalid index qualifier on main pot".to_string());
            }
            after_kw == low.len() || !bytes[after_kw].is_ascii_alphanumeric()
        };
        if prev_ok && next_ok {
            let bucket = if is_side {
                let pot_idx = parse_collect_side_pot_index(&low[after_kw..])? as usize;
                Some(pot_idx)
            } else {
                Some(0)
            };
            if found.is_some() {
                return Err("conflicting multiple pot qualifiers in collect line".to_string());
            }
            found = Some(bucket);
        }
        pos = after_kw;
    }
    Ok(found.flatten())
}

/// Resolve collect `board_idx` (`0..=2`), rejecting malformed (`board 1.5`, `board: 0`, `board xyz`,
/// trailing `board`, `pot-9`, `pot-0`) or conflicting explicit `board` / `pot-N` qualifiers.
pub fn parse_collect_board_idx_strict(
    rest: &str,
    default_bidx: u8,
    is_rit: bool,
    _is_side_pot: bool,
    allow_pot_dash_without_rit: bool,
) -> Result<u8, String> {
    let norm = normalize_summary_ws(rest);
    let low = norm.to_ascii_lowercase();
    let bytes = low.as_bytes();
    let mut explicit: Option<u8> = None;
    let mut pos = 0usize;
    while let Some(rel) = find_ascii_ci(&low[pos..], "board") {
        let abs = pos + rel;
        let prev_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let after_kw = abs + "board".len();
        let is_board_word = prev_ok && (after_kw == low.len() || !bytes[after_kw].is_ascii_alphabetic());
        if is_board_word {
            let delim_ok = bytes
                .get(after_kw)
                .is_some_and(|&b| b.is_ascii_whitespace() || b == b':');
            if !delim_ok {
                return Err(format!("invalid collect board qualifier in `{norm}`"));
            }
            let after_delim = low[after_kw..]
                .trim_start()
                .trim_start_matches(':')
                .trim_start();
            let raw_tok: String = after_delim
                .chars()
                .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | ';' | '|'))
                .collect();
            let tok = raw_tok.trim_end_matches(|c| matches!(c, '.' | ','));
            if tok.starts_with('0') {
                return Err(format!("invalid collect board index `{raw_tok}`"));
            }
            let b_num = tok
                .parse::<u8>()
                .ok()
                .filter(|&n| (1..=3).contains(&n))
                .ok_or_else(|| format!("invalid collect board index `{raw_tok}`"))?;
            let bidx = b_num - 1;
            if explicit.is_some() {
                return Err("multiple board qualifiers on collect line".to_string());
            }
            explicit = Some(bidx);
        }
        pos = after_kw;
    }

    let mut pot_board: Option<u8> = None;
    let mut pot_pos = 0usize;
    while let Some(rel) = find_ascii_ci(&low[pot_pos..], "pot") {
        let abs = pot_pos + rel;
        let prev_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let after_pot = abs + 3;
        if prev_ok {
            let preceded_by_side = abs >= 5
                && (&low[abs - 5..abs] == "side " || &low[abs - 5..abs] == "side-")
                && (abs == 5 || !bytes[abs - 6].is_ascii_alphanumeric());
            let preceded_by_main = abs >= 5
                && (&low[abs - 5..abs] == "main " || &low[abs - 5..abs] == "main-")
                && (abs == 5 || !bytes[abs - 6].is_ascii_alphanumeric());
            if preceded_by_side {
                pot_pos = after_pot;
                continue;
            }
            if preceded_by_main {
                if bytes
                    .get(after_pot)
                    .is_some_and(|&b| {
                        matches!(b, b'-' | b'#' | b':' | b'(' | b'[') || b.is_ascii_digit()
                    })
                {
                    return Err("invalid index qualifier on main pot".to_string());
                }
                let after_ws = low[after_pot..].trim_start();
                let next_tok: String = after_ws
                    .chars()
                    .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | ';' | '|'))
                    .collect();
                let clean_next = next_tok.trim_end_matches(|c| matches!(c, '.' | ','));
                if after_ws
                    .chars()
                    .next()
                    .is_some_and(|c| matches!(c, '-' | '#' | ':' | '(' | '['))
                    || (!clean_next.is_empty()
                        && clean_next.chars().next().is_some_and(|c| c.is_ascii_digit()))
                {
                    return Err(format!("invalid qualifier `{next_tok}` after main pot"));
                }
                pot_pos = after_pot;
                continue;
            }
            if let Some(&delim) = bytes.get(after_pot) {
                if matches!(delim, b'(' | b'[') {
                    return Err("invalid collect pot-board delimiter".to_string());
                }
                if matches!(delim, b'-' | b'#' | b':') {
                    let after_delim = low[after_pot + 1..].trim_start();
                    let raw_tok: String = after_delim
                        .chars()
                        .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | ';' | '|'))
                        .collect();
                    let tok = raw_tok.trim_end_matches(|c| matches!(c, '.' | ','));
                    if tok.starts_with('0') {
                        return Err(format!("invalid collect pot-board index `{raw_tok}`"));
                    }
                    let b_num = tok
                        .parse::<u8>()
                        .ok()
                        .filter(|&n| (1..=3).contains(&n))
                        .ok_or_else(|| format!("invalid collect pot-board index `{raw_tok}`"))?;
                    let idx = b_num - 1;
                    if !is_rit && !allow_pot_dash_without_rit && idx > 0 {
                        return Err("pot-board qualifier requires Run It Twice".to_string());
                    }
                    if pot_board.is_some() {
                        return Err("conflicting pot-board qualifiers on collect line".to_string());
                    }
                    pot_board = Some(idx);
                    pot_pos = after_pot;
                    continue;
                }
            }
            if after_pot == low.len() || !bytes[after_pot].is_ascii_alphanumeric() {
                let after_ws = low[after_pot..].trim_start();
                if after_ws.starts_with('(') || after_ws.starts_with('[') {
                    return Err(format!("invalid collect pot qualifier `{after_ws}`"));
                }
                if after_ws
                    .chars()
                    .next()
                    .is_some_and(|c| matches!(c, '-' | '#' | ':'))
                {
                    let after_delim = after_ws[1..].trim_start();
                    let raw_tok: String = after_delim
                        .chars()
                        .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | ';' | '|'))
                        .collect();
                    let tok = raw_tok.trim_end_matches(|c| matches!(c, '.' | ','));
                    if tok.starts_with('0') {
                        return Err(format!("invalid collect pot-board index `{raw_tok}`"));
                    }
                    let b_num = tok
                        .parse::<u8>()
                        .ok()
                        .filter(|&n| (1..=3).contains(&n))
                        .ok_or_else(|| format!("invalid collect pot-board index `{raw_tok}`"))?;
                    let idx = b_num - 1;
                    if !is_rit && !allow_pot_dash_without_rit {
                        return Err("pot-board qualifier requires Run It Twice".to_string());
                    }
                    if pot_board.is_some() {
                        return Err("conflicting pot-board qualifiers on collect line".to_string());
                    }
                    pot_board = Some(idx);
                    pot_pos = after_pot;
                    continue;
                }
                let raw_tok: String = after_ws
                    .chars()
                    .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | ';' | '|'))
                    .collect();
                let tok = raw_tok.trim_end_matches(|c| matches!(c, '.' | ','));
                if !tok.is_empty() && tok.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    if tok.starts_with('0') {
                        return Err(format!("invalid collect pot index `{raw_tok}`"));
                    }
                    let b_num = tok
                        .parse::<u8>()
                        .ok()
                        .filter(|&n| (1..=3).contains(&n))
                        .ok_or_else(|| format!("invalid collect pot index `{raw_tok}`"))?;
                    let idx = b_num - 1;
                    if !is_rit {
                        return Err("spaced pot index requires Run It Twice".to_string());
                    }
                    if pot_board.is_some() {
                        return Err("conflicting pot-board qualifiers on collect line".to_string());
                    }
                    pot_board = Some(idx);
                }
            }
        }
        pot_pos = after_pot;
    }

    match (explicit, pot_board) {
        (Some(exp), Some(pot_b)) if exp != pot_b => {
            Err("conflicting board and pot-board qualifiers on collect line".to_string())
        }
        (Some(exp), _) => Ok(exp),
        (None, Some(pot_b)) => {
            if is_rit || allow_pot_dash_without_rit {
                Ok(pot_b)
            } else {
                Ok(default_bidx)
            }
        }
        (None, None) => Ok(default_bidx),
    }
}

pub fn try_extract_all_single_board_collects_from_raw_text(
    seats: &[crate::RawSeat],
    raw_text: &str,
) -> Result<Vec<(usize, Option<usize>, Units)>, String> {
    if raw_text.is_empty() || seats.is_empty() {
        return Ok(Vec::new());
    }
    let mut order: Vec<(usize, &str)> = seats
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.player_name.is_empty())
        .map(|(i, s)| (i, s.player_name.as_str()))
        .collect();
    order.sort_by(|a, b| b.1.len().cmp(&a.1.len()));

    let mut out = Vec::new();
    let mut in_second_board = false;
    for raw_line in raw_text.lines() {
        let l = raw_line.trim();
        if l.starts_with("*** SUMMARY ***") {
            break;
        }
        if l.starts_with("*** SECOND SHOW") {
            in_second_board = true;
            continue;
        }
        if l.starts_with("*** FIRST SHOW") || l.starts_with("*** SHOW DOWN") || l.starts_with("*** SHOWDOWN") {
            in_second_board = false;
            continue;
        }
        if in_second_board || find_ascii_ci(l, "collected").is_none() {
            continue;
        }
        for &(sidx, name) in &order {
            let Some(after_name) = l.strip_prefix(name) else {
                continue;
            };
            let Some(rest) = strip_collected_keyword_ws(after_name) else {
                continue;
            };
            let rest_norm_owned = normalize_summary_ws(rest);
            let rest_norm = rest_norm_owned.as_str();
            let is_side = contains_side_pot_kw(rest_norm);
            let bidx = parse_collect_board_idx_strict(rest_norm, 0, false, is_side, true)?;
            if bidx > 0 {
                break;
            }
            let Some(amt) = parse_leading_units_local(rest_norm) else {
                break;
            };
            if amt <= 0 {
                break;
            }
            let bucket = parse_collect_pot_bucket_strict(rest_norm)?;
            out.push((sidx, bucket, amt));
            break;
        }
    }
    Ok(out)
}

fn extract_all_single_board_collects_from_raw_text(
    seats: &[crate::RawSeat],
    raw_text: &str,
) -> Vec<(usize, Option<usize>, Units)> {
    try_extract_all_single_board_collects_from_raw_text(seats, raw_text).unwrap_or_default()
}

/// Extracts single-board explicit collection constraints `(seat_idx, layer_idx, amount)` from raw
/// hand text so canonicalization and EV apply identical pot-layer constraints without empty slices.
pub fn extract_explicit_seat_layers_from_raw_text(
    seats: &[crate::RawSeat],
    raw_text: &str,
) -> Vec<(usize, usize, Units)> {
    extract_all_single_board_collects_from_raw_text(seats, raw_text)
        .into_iter()
        .filter_map(|(sidx, layer_opt, amt)| layer_opt.map(|layer_idx| (sidx, layer_idx, amt)))
        .collect()
}

/// Extracts single-board explicit collection constraints `(seat_idx, layer_idx, amount)` from raw
/// hand text and replays WPN whole-hand proportional fee deduction across ALL single-board collects
/// (both tagged `main pot`/`side pot` and untagged `pot`) when WPN reported collects GROSS of fees.
pub fn extract_explicit_seat_layers_from_raw_text_normalized(
    seats: &[crate::RawSeat],
    raw_text: &str,
    room: crate::Room,
    fees_total: Units,
    gross_pot: i128,
    chip_tolerance: Units,
    collected_total: &[Units],
) -> Vec<(usize, usize, Units)> {
    let mut all = extract_all_single_board_collects_from_raw_text(seats, raw_text);
    if all.is_empty() {
        return Vec::new();
    }
    if room == crate::Room::Wpn && fees_total > 0 {
        let sum_col: i128 = collected_total.iter().map(|&v| v as i128).sum();
        let net_pot: i128 = gross_pot - (fees_total as i128);
        let wpn_tol: i128 = (chip_tolerance.max(100)) as i128;
        if gross_pot > 0 && net_pot > 0 && (sum_col - net_pot).abs() <= wpn_tol {
            let sum_raw: i128 = all.iter().map(|&(_, _, a)| a.max(0) as i128).sum();
            let diff_gross = (sum_raw - gross_pot).abs();
            let diff_net = (sum_raw - net_pot).abs();
            if sum_raw > 0 && diff_gross <= wpn_tol && diff_gross < diff_net {
                let ded = (sum_raw - net_pot).max(0).min(sum_raw);
                if ded > 0 {
                    let mut shares: Vec<(usize, i128, i128)> = Vec::with_capacity(all.len());
                    let mut assigned: i128 = 0;
                    for (i, &(_, _, amt)) in all.iter().enumerate() {
                        let a = amt.max(0) as i128;
                        let num = ded * a;
                        let q = num / sum_raw;
                        let r = num % sum_raw;
                        assigned += q;
                        shares.push((i, q, r));
                    }
                    let mut rem = ded - assigned;
                    shares.sort_by(|a, b| {
                        b.2.cmp(&a.2)
                            .then_with(|| all[b.0].2.cmp(&all[a.0].2))
                    });
                    for s in &mut shares {
                        if rem <= 0 {
                            break;
                        }
                        if s.1 < all[s.0].2 as i128 {
                            s.1 += 1;
                            rem -= 1;
                        }
                    }
                    for (i, d, _) in shares {
                        all[i].2 = (all[i].2 - d as Units).max(0);
                    }
                }
            }
        }
    }
    all.into_iter()
        .filter_map(|(sidx, layer_opt, amt)| {
            layer_opt
                .filter(|_| amt > 0)
                .map(|layer_idx| (sidx, layer_idx, amt))
        })
        .collect()
}

/// Exact structural pot layer (Main = index 0, Side 1 = index 1, ...).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExactPotLayer {
    pub gross_units: Units,
    pub eligible_mask: u32,
}

/// Returns `true` when individual antes differ with a `0`-live-bet short ante stack
/// that is actually contested by `>= 2` taller ante+bet stacks or any live betting (`> 0`).
/// Distinguishes 2-player dead-ante HU hands (e.g. GGPoker 686/900 after BB uncalled return)
/// where rooms keep the full dead ante in the single Main pot from 3-way+ / contested side-pot ante caps.
pub fn has_capped_individual_short_ante(
    n_seats: usize,
    ante_in: &[Units],
    live_in: &[Units],
    alive: &[usize],
) -> bool {
    let n = n_seats.min(ante_in.len()).min(live_in.len());
    let ante_posters = (0..n).filter(|&i| ante_in[i] > 0).count();
    ante_posters >= 2
        && alive.iter().any(|&i| {
            i < n
                && live_in[i] == 0
                && ante_in[i] > 0
                && (0..n).any(|j| ante_in[j] > ante_in[i])
                && (alive
                    .iter()
                    .filter(|&&j| j < n && ante_in[j] + live_in[j] > ante_in[i])
                    .count()
                    >= 2
                    || alive.iter().any(|&j| j < n && live_in[j] > 0)
                    || ((0..n).filter(|&j| ante_in[j] > ante_in[i]).count() >= 2
                        && alive
                            .iter()
                            .any(|&j| j < n && ante_in[j] + live_in[j] > ante_in[i])))
        })
}

/// Constructs exact pot layers (Main + Side 1..K) from per-seat contributions and fold state.
/// Automatically separates equal/BB-ante dead money from unequal individual-ante short all-ins
/// (`bet_in[i] == 0 && ante_in[i] > 0 && exists j: ante_in[j] > ante_in[i]`).
pub fn compute_exact_pot_layers(
    n_seats: usize,
    ante_in: &[Units],
    dead_blind_in: &[Units],
    live_in: &[Units],
    folded_mask: u32,
) -> Vec<ExactPotLayer> {
    if n_seats == 0 || n_seats > 32 {
        return Vec::new();
    }
    let mut total_net_in: Units = 0;
    let mut alive: Vec<usize> = Vec::with_capacity(n_seats);
    let mut alive_mask: u32 = 0;

    for i in 0..n_seats {
        let tot_i = ante_in[i] + dead_blind_in[i] + live_in[i];
        total_net_in += tot_i;
        if (folded_mask & (1u32 << i)) == 0 && tot_i > 0 {
            alive.push(i);
            alive_mask |= 1u32 << i;
        }
    }
    if total_net_in <= 0 || alive.is_empty() {
        return Vec::new();
    }

    let has_zero_bet_short_ante =
        has_capped_individual_short_ante(n_seats, ante_in, live_in, &alive);

    let total_dead_blinds: Units = dead_blind_in[..n_seats].iter().sum();

    if has_zero_bet_short_ante {
        let ante_plus_bet: Vec<Units> = (0..n_seats).map(|i| ante_in[i] + live_in[i]).collect();
        let mut levels: Vec<Units> = alive
            .iter()
            .map(|&i| {
                if live_in[i] == 0 {
                    ante_in[i]
                } else {
                    ante_plus_bet[i]
                }
            })
            .collect();
        levels.sort_unstable();
        levels.dedup();

        let mut layers: Vec<ExactPotLayer> = Vec::with_capacity(levels.len() + 1);
        if total_dead_blinds > 0 && levels.first().copied() == Some(0) {
            layers.push(ExactPotLayer {
                gross_units: total_dead_blinds,
                eligible_mask: alive_mask,
            });
        }

        let mut prev: Units = 0;
        for &lvl in &levels {
            if lvl <= prev {
                continue;
            }
            let mut layer_amt: Units = 0;
            for &amt in &ante_plus_bet {
                if amt > prev {
                    layer_amt += amt.min(lvl) - prev;
                }
            }
            let mut elig = 0u32;
            for &i in &alive {
                if ante_plus_bet[i] >= lvl {
                    elig |= 1u32 << i;
                }
            }
            if layer_amt > 0 && elig != 0 {
                layers.push(ExactPotLayer {
                    gross_units: layer_amt,
                    eligible_mask: elig,
                });
            }
            prev = lvl;
        }

        if total_dead_blinds > 0 && levels.first().copied() != Some(0) {
            if let Some(first) = layers.first_mut() {
                first.gross_units += total_dead_blinds;
            } else {
                layers.push(ExactPotLayer {
                    gross_units: total_dead_blinds,
                    eligible_mask: alive_mask,
                });
            }
        }

        let over: Units = ante_plus_bet.iter().map(|&a| (a - prev).max(0)).sum();
        if over > 0 {
            if let Some(last) = layers.last_mut() {
                last.gross_units += over;
            } else {
                layers.push(ExactPotLayer {
                    gross_units: over,
                    eligible_mask: alive_mask,
                });
            }
        }
        return layers;
    }

    let total_dead_posts: Units = ante_in[..n_seats].iter().sum::<Units>() + total_dead_blinds;
    let mut levels: Vec<Units> = alive.iter().map(|&i| live_in[i]).collect();
    levels.sort_unstable();
    levels.dedup();

    let any_zero_bet_alive = alive.iter().any(|&i| live_in[i] == 0);
    let mut layers: Vec<ExactPotLayer> = Vec::with_capacity(levels.len() + 1);
    if total_dead_posts > 0 && any_zero_bet_alive {
        layers.push(ExactPotLayer {
            gross_units: total_dead_posts,
            eligible_mask: alive_mask,
        });
    }

    let mut prev: Units = 0;
    for &lvl in &levels {
        if lvl <= prev {
            continue;
        }
        let mut layer_amt: Units = 0;
        for &amt in &live_in[..n_seats] {
            if amt > prev {
                layer_amt += amt.min(lvl) - prev;
            }
        }
        let mut elig = 0u32;
        for &i in &alive {
            if live_in[i] >= lvl {
                elig |= 1u32 << i;
            }
        }
        if layer_amt > 0 && elig != 0 {
            layers.push(ExactPotLayer {
                gross_units: layer_amt,
                eligible_mask: elig,
            });
        }
        prev = lvl;
    }

    if total_dead_posts > 0 && !any_zero_bet_alive {
        if let Some(first) = layers.first_mut() {
            first.gross_units += total_dead_posts;
        } else {
            layers.push(ExactPotLayer {
                gross_units: total_dead_posts,
                eligible_mask: alive_mask,
            });
        }
    }

    let over: Units = live_in[..n_seats].iter().map(|&a| (a - prev).max(0)).sum();
    if over > 0 {
        if let Some(last) = layers.last_mut() {
            last.gross_units += over;
        } else {
            layers.push(ExactPotLayer {
                gross_units: over,
                eligible_mask: alive_mask,
            });
        }
    }
    layers
}

/// Verifies that every seat's total collected amount is mathematically achievable from the pot layers
/// that seat contributed into (single-board, non-RIT, non-cashout hands).
/// Returns `Err(excess_units)` if any player or subset of short-stacked players collected more than their ceiling.
pub fn check_payout_allocation_feasible(
    layers: &[ExactPotLayer],
    collected: &[Units],
    splash_dropped: Units,
    chip_tol: Units,
) -> Result<(), Units> {
    if layers.is_empty() {
        return Ok(());
    }
    let splash_bonus = splash_dropped.max(0);
    // 1. Per-player entitlement ceiling
    for (i, &col) in collected.iter().enumerate() {
        if col <= 0 || i >= 32 {
            continue;
        }
        let bit = 1u32 << i;
        let mut max_winnable: Units = 0;
        for (r, l) in layers.iter().enumerate() {
            if (l.eligible_mask & bit) != 0 {
                max_winnable += l.gross_units;
                if r == 0 {
                    max_winnable += splash_bonus;
                }
            }
        }
        if col > max_winnable + chip_tol {
            return Err(col - max_winnable);
        }
    }

    // 2. Prefix-cut check: players ineligible for layer `k` together can only collect from layers `0..k`.
    for k in 1..layers.len() {
        let prefix_cap: Units = layers[..k].iter().map(|l| l.gross_units).sum::<Units>() + splash_bonus;
        let mask_k = layers[k].eligible_mask;
        let ineligible_sum: Units = collected
            .iter()
            .enumerate()
            .filter(|&(i, &c)| c > 0 && i < 32 && (mask_k & (1u32 << i)) == 0)
            .map(|(_, &c)| c)
            .sum();
        if ineligible_sum > prefix_cap + chip_tol {
            return Err(ineligible_sum - prefix_cap);
        }
    }
    Ok(())
}

/// Determines whether `>= 2` untagged `"collected X from pot"` payouts genuinely reflect splitting
/// at least one pot layer, as opposed to distinct winners winning whole unsplit Main/Side pots.
pub fn untagged_collects_indicate_split(
    layers: &[ExactPotLayer],
    winners_collected: &[Units],
    fees: Units,
    splash_dropped: Units,
    chip_tol: Units,
) -> bool {
    if winners_collected.len() <= 1 {
        return false;
    }
    if layers.len() <= 1 || winners_collected.len() > layers.len() {
        return true;
    }
    if layers.len() > 10 {
        return true;
    }
    let splash_bonus = splash_dropped.max(0);
    let total_gross: Units = layers.iter().map(|l| l.gross_units).sum();
    let net_after = (total_gross - fees.max(0)).max(0);

    let matches_subset = |mask: u16, target: Units| -> bool {
        let mut sum_gross: Units = 0;
        for (idx, l) in layers.iter().enumerate() {
            if (mask & (1u16 << idx)) != 0 {
                sum_gross += l.gross_units;
            }
        }
        let with_splash = if (mask & 1) != 0 { splash_bonus } else { 0 };
        let gross_opt = sum_gross + with_splash;
        if (target - gross_opt).abs() <= chip_tol {
            return true;
        }
        if fees > 0 && total_gross > 0 {
            let prop_net = ((sum_gross as i128 * net_after as i128) / total_gross as i128) as Units
                + with_splash;
            let unprop_net = (gross_opt - fees).max(0);
            if (target - prop_net).abs() <= chip_tol || (target - unprop_net).abs() <= chip_tol {
                return true;
            }
        }
        false
    };

    fn can_assign_disjoint(
        w_idx: usize,
        used_mask: u16,
        n_layers: usize,
        winners: &[Units],
        matches_subset: &dyn Fn(u16, Units) -> bool,
    ) -> bool {
        if w_idx == winners.len() {
            return true;
        }
        let rem_avail = ((1u16 << n_layers) - 1) & !used_mask;
        let target = winners[w_idx];
        let mut sub = rem_avail;
        while sub > 0 {
            if matches_subset(sub, target)
                && can_assign_disjoint(w_idx + 1, used_mask | sub, n_layers, winners, matches_subset)
            {
                return true;
            }
            sub = (sub - 1) & rem_avail;
        }
        false
    }

    !can_assign_disjoint(0, 0, layers.len(), winners_collected, &matches_subset)
}

const MAX_EXACT_LAYERS: usize = 16;
const MAX_FLOW_V: usize = 64;

/// Classification of summary pot declarations relative to gross layers and fees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClassifiedDeclaredPots {
    None,
    Gross,
    Net(Vec<Units>),
    PartialNet(Vec<Option<Units>>),
    Invalid(Units),
}

/// Optional declared summary breakdown (`Main pot`, `Side pot...`) passed to joint feasibility validation.
#[derive(Copy, Clone, Debug)]
pub struct DeclaredPotBreakdown<'a> {
    pub main_pot: Option<Units>,
    pub side_pots: &'a [Units],
}

pub fn classify_declared_pot_layers(
    eff_g: &[i128],
    fees_nn: i128,
    splash_bonus: i128,
    chip_tolerance: Units,
    declared: Option<DeclaredPotBreakdown<'_>>,
) -> ClassifiedDeclaredPots {
    let n_layers = eff_g.len();
    if n_layers == 0 {
        return ClassifiedDeclaredPots::None;
    }
    let Some(decl) = declared else {
        return ClassifiedDeclaredPots::None;
    };
    if decl.main_pot.is_none() && decl.side_pots.is_empty() {
        return ClassifiedDeclaredPots::None;
    }
    if decl.side_pots.len() >= n_layers {
        return ClassifiedDeclaredPots::Invalid(1);
    }
    let ct = chip_tolerance as i128;
    let total_gross: i128 = eff_g.iter().sum();
    let total_net: i128 = (total_gross - fees_nn.max(0)).max(0);
    let splash_tol0 = if splash_bonus > 0 { ct } else { 0 };
    let gross_matches_main = |val: i128| -> bool {
        (val - eff_g[0]).abs() <= splash_tol0
            || (splash_bonus > 0 && (val - (eff_g[0] - splash_bonus)).abs() <= ct)
    };

    let mut explicit_decl: Vec<Option<i128>> = vec![None; n_layers];
    if let Some(mp_raw) = decl.main_pot {
        explicit_decl[0] = Some(mp_raw as i128);
    }
    for (idx, &sp) in decl.side_pots.iter().enumerate() {
        explicit_decl[idx + 1] = Some(sp as i128);
    }
    let present_cnt = explicit_decl.iter().filter(|v| v.is_some()).count();
    if present_cnt == 0 {
        return ClassifiedDeclaredPots::None;
    }

    let all_present_gross = explicit_decl.iter().enumerate().all(|(r, opt)| match opt {
        None => true,
        Some(v) if r == 0 => gross_matches_main(*v),
        Some(v) => *v == eff_g[r],
    });
    if all_present_gross {
        return ClassifiedDeclaredPots::Gross;
    }

    let mut sum_present_net: i128 = 0;
    let mut sum_present_gross: i128 = 0;
    let mut absent_idx: Option<usize> = None;
    for (r, opt) in explicit_decl.iter().enumerate() {
        if let Some(v) = opt {
            let layer_tol = if r == 0 && splash_bonus > 0 { ct } else { 0 };
            let lo_r = (eff_g[r] - fees_nn.max(0)).max(0) - layer_tol;
            let hi_r = eff_g[r] + layer_tol;
            if *v < lo_r || *v > hi_r {
                return ClassifiedDeclaredPots::Invalid(
                    (*v - eff_g[r]).abs().max(1).min(i64::MAX as i128) as Units,
                );
            }
            sum_present_net += *v;
            sum_present_gross += eff_g[r];
        } else {
            absent_idx = Some(r);
        }
    }

    if fees_nn <= 0 {
        let diff = (sum_present_net - sum_present_gross)
            .abs()
            .max(1)
            .min(i64::MAX as i128) as Units;
        return ClassifiedDeclaredPots::Invalid(diff);
    }

    let sum_tol = if splash_bonus > 0 {
        (n_layers as i128) * ct
    } else {
        0
    };

    if present_cnt == n_layers {
        if (sum_present_net - total_net).abs() <= sum_tol {
            return ClassifiedDeclaredPots::Net(
                explicit_decl.into_iter().map(|v| v.unwrap() as Units).collect(),
            );
        }
        let diff = (sum_present_net - total_net)
            .abs()
            .max(1)
            .min(i64::MAX as i128) as Units;
        return ClassifiedDeclaredPots::Invalid(diff);
    }

    let missing_tol = if splash_bonus > 0 { sum_tol } else { 0 };
    if present_cnt + 1 == n_layers {
        let m = absent_idx.expect("exactly one absent layer");
        let rem = total_net - sum_present_net;
        let layer_tol_m = if m == 0 && splash_bonus > 0 { ct } else { 0 };
        let lo_m = (eff_g[m] - fees_nn).max(0) - layer_tol_m;
        let hi_m = eff_g[m] + layer_tol_m;
        if rem < 0 || rem < lo_m - missing_tol || rem > hi_m + missing_tol {
            let diff = (rem - total_net.min(hi_m)).abs().max(1).min(i64::MAX as i128) as Units;
            return ClassifiedDeclaredPots::Invalid(diff);
        }
        explicit_decl[m] = Some(rem);
        return ClassifiedDeclaredPots::Net(
            explicit_decl.into_iter().map(|v| v.unwrap() as Units).collect(),
        );
    }

    let sum_absent_gross = total_gross - sum_present_gross;
    if (sum_present_gross - sum_present_net) > fees_nn + missing_tol
        || (total_net - sum_present_net) > sum_absent_gross + missing_tol
        || sum_present_net > total_net + missing_tol
    {
        return ClassifiedDeclaredPots::Invalid(1);
    }

    ClassifiedDeclaredPots::PartialNet(
        explicit_decl
            .into_iter()
            .map(|o| o.map(|v| v.clamp(0, i64::MAX as i128) as Units))
            .collect(),
    )
}

/// Deterministically resolves `ClassifiedDeclaredPots::PartialNet` into concrete per-layer net
/// amounts matching conserved `total_net`. Unknown layers receive proportional share of the
/// remaining net using largest-remainder allocation tie-broken by lowest layer index.
pub fn resolve_partial_declared_net_layers(
    eff_g: &[i128],
    fees_nn: i128,
    splash_bonus: i128,
    partial: &[Option<Units>],
) -> Option<Vec<Units>> {
    resolve_partial_declared_net_layers_with_floors(eff_g, fees_nn, splash_bonus, partial, &[])
}

pub fn resolve_partial_declared_net_layers_with_explicit(
    eff_g: &[i128],
    fees_nn: i128,
    splash_bonus: i128,
    partial: &[Option<Units>],
    explicit_seat_layer: &[(usize, usize, Units)],
) -> Option<Vec<Units>> {
    let mut floors = vec![0i128; eff_g.len()];
    for &(_, r, amt) in explicit_seat_layer {
        if amt > 0 && r < floors.len() {
            floors[r] = floors[r].saturating_add(amt as i128);
        }
    }
    resolve_partial_declared_net_layers_with_floors(eff_g, fees_nn, splash_bonus, partial, &floors)
}

pub fn resolve_partial_declared_net_layers_with_floors(
    eff_g: &[i128],
    fees_nn: i128,
    splash_bonus: i128,
    partial: &[Option<Units>],
    unpinned_floors: &[i128],
) -> Option<Vec<Units>> {
    let n = eff_g.len();
    if n == 0 || partial.len() != n {
        return None;
    }
    let total_gross: i128 = eff_g.iter().sum();
    let total_net: i128 = (total_gross - fees_nn.max(0)).max(0);
    let mut known_sum: i128 = 0;
    let mut unknown_indices: Vec<usize> = Vec::new();
    let mut unknown_gross: i128 = 0;
    let mut resolved: Vec<i128> = vec![0; n];

    for r in 0..n {
        if let Some(v) = partial[r] {
            let vi = v as i128;
            if vi < 0 {
                return None;
            }
            known_sum = known_sum.checked_add(vi)?;
            resolved[r] = vi;
        } else {
            if eff_g[r] < 0 {
                return None;
            }
            unknown_indices.push(r);
            unknown_gross = unknown_gross.checked_add(eff_g[r])?;
        }
    }

    if unknown_indices.is_empty() {
        return Some(
            resolved
                .into_iter()
                .map(|v| v.clamp(0, i64::MAX as i128) as Units)
                .collect(),
        );
    }

    let rem_net = if splash_bonus == 0 {
        if known_sum > total_net || (total_net - known_sum) > unknown_gross {
            return None;
        }
        total_net - known_sum
    } else {
        (total_net - known_sum).clamp(0, unknown_gross)
    };

    if unknown_gross == 0 {
        if rem_net != 0 {
            return None;
        }
        return Some(
            resolved
                .into_iter()
                .map(|v| v.clamp(0, i64::MAX as i128) as Units)
                .collect(),
        );
    }

    let mut floor_sum: i128 = 0;
    let mut floor_vec: Vec<(usize, i128)> = Vec::with_capacity(unknown_indices.len());
    let mut use_floors = !unpinned_floors.is_empty();
    for &idx in &unknown_indices {
        let fl = unpinned_floors
            .get(idx)
            .copied()
            .unwrap_or(0)
            .clamp(0, eff_g[idx]);
        floor_sum = floor_sum.saturating_add(fl);
        floor_vec.push((idx, fl));
    }
    if floor_sum > rem_net {
        use_floors = false;
    }

    if use_floors && floor_sum > 0 {
        let slack_net = rem_net - floor_sum;
        let mut total_room: i128 = 0;
        for &(idx, fl) in &floor_vec {
            resolved[idx] = fl;
            total_room += (eff_g[idx] - fl).max(0);
        }
        if slack_net == 0 {
            return Some(
                resolved
                    .into_iter()
                    .map(|v| v.clamp(0, i64::MAX as i128) as Units)
                    .collect(),
            );
        }
        if total_room > 0 {
            let mut added_sum: i128 = 0;
            let mut rems: Vec<(i128, usize)> = Vec::with_capacity(floor_vec.len());
            for &(idx, fl) in &floor_vec {
                let rm = (eff_g[idx] - fl).max(0);
                let (add_fl, rmd) = if let Some(num) = slack_net.checked_mul(rm) {
                    (num / total_room, num % total_room)
                } else {
                    let q = slack_net / total_room;
                    let r = slack_net % total_room;
                    let base = q.saturating_mul(rm);
                    if let Some(rmul) = r.checked_mul(rm) {
                        (base + rmul / total_room, rmul % total_room)
                    } else {
                        (base, 0)
                    }
                };
                let capped = add_fl.min(rm);
                resolved[idx] += capped;
                added_sum += capped;
                rems.push((rmd, idx));
            }
            let mut left = slack_net - added_sum;
            rems.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            for &(_, idx) in &rems {
                if left <= 0 {
                    break;
                }
                if resolved[idx] < eff_g[idx] {
                    resolved[idx] += 1;
                    left -= 1;
                }
            }
            if left > 0 {
                for &idx in &unknown_indices {
                    if left <= 0 {
                        break;
                    }
                    let room = eff_g[idx] - resolved[idx];
                    if room > 0 {
                        let add = room.min(left);
                        resolved[idx] += add;
                        left -= add;
                    }
                }
            }
            return Some(
                resolved
                    .into_iter()
                    .map(|v| v.clamp(0, i64::MAX as i128) as Units)
                    .collect(),
            );
        }
    }

    let mut assigned_sum: i128 = 0;
    let mut rems: Vec<(i128, usize)> = Vec::with_capacity(unknown_indices.len());
    for &idx in &unknown_indices {
        let (floor_val, remainder) = if let Some(num) = rem_net.checked_mul(eff_g[idx]) {
            (num / unknown_gross, num % unknown_gross)
        } else {
            // Avoid overflow if eff_g exceeds sqrt(i128::MAX)
            let q = rem_net / unknown_gross;
            let r = rem_net % unknown_gross;
            let base = q.saturating_mul(eff_g[idx]);
            if let Some(rmul) = r.checked_mul(eff_g[idx]) {
                (base + rmul / unknown_gross, rmul % unknown_gross)
            } else {
                (base, 0)
            }
        };
        let capped = floor_val.min(eff_g[idx]);
        resolved[idx] = capped;
        assigned_sum += capped;
        rems.push((remainder, idx));
    }

    let mut left = rem_net - assigned_sum;
    rems.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for &(_, idx) in &rems {
        if left <= 0 {
            break;
        }
        if resolved[idx] < eff_g[idx] {
            resolved[idx] += 1;
            left -= 1;
        }
    }
    if left > 0 {
        for &idx in &unknown_indices {
            if left <= 0 {
                break;
            }
            let room = eff_g[idx] - resolved[idx];
            if room > 0 {
                let add = room.min(left);
                resolved[idx] += add;
                left -= add;
            }
        }
    }

    Some(
        resolved
            .into_iter()
            .map(|v| v.clamp(0, i64::MAX as i128) as Units)
            .collect(),
    )
}

#[inline]
fn eval_5(cards: [Card; 5]) -> u32 {
    let mut ranks = [0u8; 5];
    let mut rank_counts = [0u8; 13];
    let s0 = cards[0].suit();
    let mut is_flush = true;
    for (i, c) in cards.iter().enumerate() {
        let r = c.rank();
        ranks[i] = r;
        rank_counts[r as usize] += 1;
        if c.suit() != s0 {
            is_flush = false;
        }
    }
    ranks.sort_unstable_by(|a, b| b.cmp(a));

    let mut groups: [(u8, u8); 5] = [(0, 0); 5];
    let mut n_groups = 0usize;
    for r in (0..13u8).rev() {
        let cnt = rank_counts[r as usize];
        if cnt > 0 {
            groups[n_groups] = (cnt, r);
            n_groups += 1;
        }
    }
    groups[..n_groups].sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let straight_hi = if n_groups == 5 {
        if ranks[0] - ranks[4] == 4 {
            Some(ranks[0])
        } else if ranks == [12, 3, 2, 1, 0] {
            Some(3) // A-2-3-4-5 wheel (5-high)
        } else {
            None
        }
    } else {
        None
    };

    let pack = |cat: u32, k0: u8, k1: u8, k2: u8, k3: u8, k4: u8| -> u32 {
        (cat << 20)
            | ((k0 as u32) << 16)
            | ((k1 as u32) << 12)
            | ((k2 as u32) << 8)
            | ((k3 as u32) << 4)
            | (k4 as u32)
    };

    if is_flush {
        if let Some(hi) = straight_hi {
            return pack(8, hi, 0, 0, 0, 0);
        }
    }
    if groups[0].0 == 4 {
        return pack(7, groups[0].1, groups[1].1, 0, 0, 0);
    }
    if groups[0].0 == 3 && groups[1].0 == 2 {
        return pack(6, groups[0].1, groups[1].1, 0, 0, 0);
    }
    if is_flush {
        return pack(5, ranks[0], ranks[1], ranks[2], ranks[3], ranks[4]);
    }
    if let Some(hi) = straight_hi {
        return pack(4, hi, 0, 0, 0, 0);
    }
    if groups[0].0 == 3 {
        return pack(3, groups[0].1, groups[1].1, groups[2].1, 0, 0);
    }
    if groups[0].0 == 2 && groups[1].0 == 2 {
        return pack(2, groups[0].1, groups[1].1, groups[2].1, 0, 0);
    }
    if groups[0].0 == 2 {
        return pack(1, groups[0].1, groups[1].1, groups[2].1, groups[3].1, 0);
    }
    pack(0, ranks[0], ranks[1], ranks[2], ranks[3], ranks[4])
}

/// Evaluates the exact 5-card Short Deck (6+, ranks `6..A`) hand rank:
/// Flush (`cat=6`) beats Full House (`cat=5`), and wheel straight is `A-6-7-8-9` (`Some(7)`).
#[inline]
fn eval_short_deck_5(cards: [Card; 5]) -> Option<u32> {
    let mut ranks = [0u8; 5];
    let mut rank_counts = [0u8; 13];
    let s0 = cards[0].suit();
    let mut is_flush = true;
    for (i, c) in cards.iter().enumerate() {
        let r = c.rank();
        if r < 4 {
            return None;
        }
        ranks[i] = r;
        rank_counts[r as usize] += 1;
        if c.suit() != s0 {
            is_flush = false;
        }
    }
    ranks.sort_unstable_by(|a, b| b.cmp(a));

    let mut groups: [(u8, u8); 5] = [(0, 0); 5];
    let mut n_groups = 0usize;
    for r in (4..13u8).rev() {
        let cnt = rank_counts[r as usize];
        if cnt > 0 {
            groups[n_groups] = (cnt, r);
            n_groups += 1;
        }
    }
    groups[..n_groups].sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let straight_hi = if n_groups == 5 {
        if ranks[0] - ranks[4] == 4 {
            Some(ranks[0])
        } else if ranks == [12, 7, 6, 5, 4] {
            Some(7) // A-6-7-8-9 wheel (9-high)
        } else {
            None
        }
    } else {
        None
    };

    let pack = |cat: u32, k0: u8, k1: u8, k2: u8, k3: u8, k4: u8| -> u32 {
        (cat << 20)
            | ((k0 as u32) << 16)
            | ((k1 as u32) << 12)
            | ((k2 as u32) << 8)
            | ((k3 as u32) << 4)
            | (k4 as u32)
    };

    if is_flush {
        if let Some(hi) = straight_hi {
            return Some(pack(8, hi, 0, 0, 0, 0));
        }
    }
    if groups[0].0 == 4 {
        return Some(pack(7, groups[0].1, groups[1].1, 0, 0, 0));
    }
    if is_flush {
        return Some(pack(6, ranks[0], ranks[1], ranks[2], ranks[3], ranks[4]));
    }
    if groups[0].0 == 3 && groups[1].0 == 2 {
        return Some(pack(5, groups[0].1, groups[1].1, 0, 0, 0));
    }
    if let Some(hi) = straight_hi {
        return Some(pack(4, hi, 0, 0, 0, 0));
    }
    if groups[0].0 == 3 {
        return Some(pack(3, groups[0].1, groups[1].1, groups[2].1, 0, 0));
    }
    if groups[0].0 == 2 && groups[1].0 == 2 {
        return Some(pack(2, groups[0].1, groups[1].1, groups[2].1, 0, 0));
    }
    if groups[0].0 == 2 {
        return Some(pack(1, groups[0].1, groups[1].1, groups[2].1, groups[3].1, 0));
    }
    Some(pack(0, ranks[0], ranks[1], ranks[2], ranks[3], ranks[4]))
}

/// Evaluates the exact 7-card Short Deck (6+) hand rank (`None` if invalid, `< 6`, or duplicated).
pub fn eval_short_deck_7(hole: [Card; 2], board: [Card; 5]) -> Option<u32> {
    let all = [hole[0], hole[1], board[0], board[1], board[2], board[3], board[4]];
    let mut seen: u64 = 0;
    for c in all {
        if !c.is_valid() || c.rank() < 4 {
            return None;
        }
        let bit = 1u64 << (c.0 as u32);
        if (seen & bit) != 0 {
            return None;
        }
        seen |= bit;
    }
    let mut best = 0u32;
    for skip_a in 0..6usize {
        for skip_b in (skip_a + 1)..7usize {
            let mut five = [all[0]; 5];
            let mut idx = 0usize;
            for (k, &c) in all.iter().enumerate() {
                if k != skip_a && k != skip_b {
                    five[idx] = c;
                    idx += 1;
                }
            }
            let score = eval_short_deck_5(five)?;
            if score > best {
                best = score;
            }
        }
    }
    Some(best)
}

/// Evaluates the exact 7-card Texas Hold'em hand rank (`None` if any card is invalid or duplicated).
pub fn eval_nlh_7(hole: [Card; 2], board: [Card; 5]) -> Option<u32> {
    let all = [hole[0], hole[1], board[0], board[1], board[2], board[3], board[4]];
    let mut seen: u64 = 0;
    for c in all {
        if !c.is_valid() {
            return None;
        }
        let bit = 1u64 << (c.0 as u32);
        if (seen & bit) != 0 {
            return None;
        }
        seen |= bit;
    }
    let mut best = 0u32;
    for skip_a in 0..6usize {
        for skip_b in (skip_a + 1)..7usize {
            let mut five = [all[0]; 5];
            let mut idx = 0usize;
            for (k, &c) in all.iter().enumerate() {
                if k != skip_a && k != skip_b {
                    five[idx] = c;
                    idx += 1;
                }
            }
            let score = eval_5(five);
            if score > best {
                best = score;
            }
        }
    }
    Some(best)
}

/// Evaluates the exact Omaha (PLO4/5/6, using strictly 2 hole cards + 3 board cards) hand rank.
pub fn eval_plo_hand(hole: &[Card], board: [Card; 5]) -> Option<u32> {
    if !(4..=6).contains(&hole.len()) {
        return None;
    }
    let mut seen: u64 = 0;
    for &c in board.iter().chain(hole.iter()) {
        if !c.is_valid() {
            return None;
        }
        let bit = 1u64 << (c.0 as u32);
        if (seen & bit) != 0 {
            return None;
        }
        seen |= bit;
    }
    let mut best = 0u32;
    for i in 0..hole.len() {
        for j in (i + 1)..hole.len() {
            for a in 0..3usize {
                for b in (a + 1)..4usize {
                    for c in (b + 1)..5usize {
                        let score = eval_5([hole[i], hole[j], board[a], board[b], board[c]]);
                        if score > best {
                            best = score;
                        }
                    }
                }
            }
        }
    }
    Some(best)
}

/// Shared NLH single-board showdown rank, 1-card partial exposure, and forced-board-tie context.
#[derive(Clone, Debug)]
pub struct NlhShowdownContext {
    pub ranks: Vec<Option<u32>>,
    pub partial_cards: Vec<Option<Card>>,
    pub board: [Card; 5],
    pub dead_mask: u64,
}

fn one_card_rank_bounds(known: Card, board: [Card; 5], dead_mask: u64) -> Option<(u32, u32)> {
    let mut lo = u32::MAX;
    let mut hi = 0u32;
    for c2_raw in 0..52u8 {
        if c2_raw == known.0 || (dead_mask & (1u64 << (c2_raw as u32))) != 0 {
            continue;
        }
        if let Some(rk) = eval_nlh_7([known, Card(c2_raw)], board) {
            lo = lo.min(rk);
            hi = hi.max(rk);
        }
    }
    (lo <= hi).then_some((lo, hi))
}

fn one_card_completions(known: Card, board: [Card; 5], dead_mask: u64) -> Vec<(u8, u32)> {
    let mut out = Vec::with_capacity(47);
    for c2_raw in 0..52u8 {
        if c2_raw == known.0 || (dead_mask & (1u64 << (c2_raw as u32))) != 0 {
            continue;
        }
        if let Some(rk) = eval_nlh_7([known, Card(c2_raw)], board) {
            out.push((c2_raw, rk));
        }
    }
    out
}

fn can_assign_disjoint_tie_group(
    target_rk: u32,
    one_card_comps: &[Vec<(u8, u32)>],
    hidden_cnt: usize,
    board: [Card; 5],
    dead_mask: u64,
) -> bool {
    if target_rk < eval_5(board) {
        return false;
    }
    for comps in one_card_comps {
        if !comps.iter().any(|&(_, rk)| rk == target_rk) {
            return false;
        }
    }
    let hidden_pairs: Vec<(u8, u8)> = if hidden_cnt > 0 {
        let mut hp = Vec::new();
        for c1_raw in 0..51u8 {
            if (dead_mask & (1u64 << (c1_raw as u32))) != 0 {
                continue;
            }
            let c1 = Card(c1_raw);
            for c2_raw in (c1_raw + 1)..52u8 {
                if (dead_mask & (1u64 << (c2_raw as u32))) != 0 {
                    continue;
                }
                if eval_nlh_7([c1, Card(c2_raw)], board) == Some(target_rk) {
                    hp.push((c1_raw, c2_raw));
                }
            }
        }
        if hp.len() < hidden_cnt {
            return false;
        }
        hp
    } else {
        Vec::new()
    };

    fn dfs_hidden(
        start_idx: usize,
        rem_hidden: usize,
        used_mask: u64,
        hidden_pairs: &[(u8, u8)],
        budget: &mut usize,
    ) -> bool {
        if rem_hidden == 0 {
            return true;
        }
        if *budget == 0 || start_idx + rem_hidden > hidden_pairs.len() {
            return false;
        }
        *budget -= 1;
        for idx in start_idx..=hidden_pairs.len() - rem_hidden {
            let (c1, c2) = hidden_pairs[idx];
            let pair_mask = (1u64 << (c1 as u32)) | (1u64 << (c2 as u32));
            if (used_mask & pair_mask) != 0 {
                continue;
            }
            if dfs_hidden(idx + 1, rem_hidden - 1, used_mask | pair_mask, hidden_pairs, budget) {
                return true;
            }
            if *budget == 0 {
                break;
            }
        }
        false
    }

    fn dfs_one_card(
        idx: usize,
        target_rk: u32,
        one_card_comps: &[Vec<(u8, u32)>],
        used_mask: u64,
        hidden_cnt: usize,
        hidden_pairs: &[(u8, u8)],
        budget: &mut usize,
    ) -> bool {
        if idx == one_card_comps.len() {
            if hidden_cnt == 0 {
                return true;
            }
            return dfs_hidden(0, hidden_cnt, used_mask, hidden_pairs, budget);
        }
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        for &(c2_raw, rk) in &one_card_comps[idx] {
            if rk != target_rk {
                continue;
            }
            let bit = 1u64 << (c2_raw as u32);
            if (used_mask & bit) != 0 {
                continue;
            }
            if dfs_one_card(
                idx + 1,
                target_rk,
                one_card_comps,
                used_mask | bit,
                hidden_cnt,
                hidden_pairs,
                budget,
            ) {
                return true;
            }
            if *budget == 0 {
                break;
            }
        }
        false
    }

    let mut budget = 16_384usize;
    dfs_one_card(
        0,
        target_rk,
        one_card_comps,
        dead_mask,
        hidden_cnt,
        &hidden_pairs,
        &mut budget,
    )
}

fn seat_min_rank(ctx: &NlhShowdownContext, seat_idx: usize) -> Option<u32> {
    if let Some(rk) = ctx.ranks.get(seat_idx).copied().flatten() {
        return Some(rk);
    }
    if let Some(known) = ctx.partial_cards.get(seat_idx).copied().flatten() {
        return one_card_rank_bounds(known, ctx.board, ctx.dead_mask).map(|(lo, _)| lo);
    }
    Some(eval_5(ctx.board))
}

fn resolve_tie_group_rank(
    group_mask: u32,
    ranks: &[Option<u32>],
    showdown_ctx: Option<&NlhShowdownContext>,
) -> Option<Option<u32>> {
    let mut group_rk: Option<u32> = None;
    let mut m = group_mask;
    while m != 0 {
        let s = m.trailing_zeros() as usize;
        m &= m - 1;
        if let Some(rk) = ranks.get(s).copied().flatten() {
            if let Some(prev) = group_rk {
                if prev != rk {
                    return None;
                }
            } else {
                group_rk = Some(rk);
            }
        }
    }
    if let Some(ctx) = showdown_ctx {
        let mut one_card_comps: Vec<Vec<(u8, u32)>> = Vec::new();
        let mut hidden_cnt = 0usize;
        let mut pm = group_mask;
        while pm != 0 {
            let s = pm.trailing_zeros() as usize;
            pm &= pm - 1;
            if ranks.get(s).copied().flatten().is_none() {
                if let Some(known) = ctx.partial_cards.get(s).copied().flatten() {
                    let comps = one_card_completions(known, ctx.board, ctx.dead_mask);
                    if comps.is_empty() {
                        return None;
                    }
                    one_card_comps.push(comps);
                } else {
                    hidden_cnt += 1;
                }
            }
        }
        if let Some(target_rk) = group_rk {
            if (!one_card_comps.is_empty() || hidden_cnt > 0)
                && !can_assign_disjoint_tie_group(
                    target_rk,
                    &one_card_comps,
                    hidden_cnt,
                    ctx.board,
                    ctx.dead_mask,
                )
            {
                return None;
            }
        } else if !one_card_comps.is_empty() {
            let mut cand_rks: Vec<u32> = one_card_comps[0].iter().map(|&(_, rk)| rk).collect();
            cand_rks.sort_unstable();
            cand_rks.dedup();
            let feasible = cand_rks.into_iter().any(|r| {
                can_assign_disjoint_tie_group(
                    r,
                    &one_card_comps,
                    hidden_cnt,
                    ctx.board,
                    ctx.dead_mask,
                )
            });
            if !feasible {
                return None;
            }
        }
    }
    Some(group_rk)
}

fn can_1card_hand_beat(known: Card, board: [Card; 5], dead_mask: u64, target_rk: u32) -> bool {
    let cat = target_rk >> 20;
    if cat == 8 && ((target_rk >> 16) & 0xF) == 12 {
        return false;
    }
    for c2_raw in 0..52u8 {
        if c2_raw == known.0 || (dead_mask & (1u64 << (c2_raw as u32))) != 0 {
            continue;
        }
        if let Some(rk) = eval_nlh_7([known, Card(c2_raw)], board) {
            if rk > target_rk {
                return true;
            }
        }
    }
    false
}

fn can_1card_hand_lose_to(known: Card, board: [Card; 5], dead_mask: u64, target_rk: u32) -> bool {
    if target_rk <= eval_5(board) {
        return false;
    }
    for c2_raw in 0..52u8 {
        if c2_raw == known.0 || (dead_mask & (1u64 << (c2_raw as u32))) != 0 {
            continue;
        }
        if let Some(rk) = eval_nlh_7([known, Card(c2_raw)], board) {
            if rk < target_rk {
                return true;
            }
        }
    }
    false
}

#[inline]
fn can_seat_beat_rank(ctx: &NlhShowdownContext, seat_idx: usize, target_rk: u32) -> bool {
    if let Some(known) = ctx.partial_cards.get(seat_idx).copied().flatten() {
        can_1card_hand_beat(known, ctx.board, ctx.dead_mask, target_rk)
    } else {
        can_any_hidden_hand_beat(ctx.board, ctx.dead_mask, target_rk)
    }
}

#[inline]
fn can_seat_lose_to_rank(ctx: &NlhShowdownContext, seat_idx: usize, target_rk: u32) -> bool {
    if let Some(known) = ctx.partial_cards.get(seat_idx).copied().flatten() {
        can_1card_hand_lose_to(known, ctx.board, ctx.dead_mask, target_rk)
    } else {
        can_any_hidden_hand_lose_to(ctx.board, ctx.dead_mask, target_rk)
    }
}

/// Returns `true` iff at least one hidden 2-card holding outside `dead_mask`
/// strictly beats `target_rk` on `board`.
pub fn can_any_hidden_hand_beat(board: [Card; 5], dead_mask: u64, target_rk: u32) -> bool {
    let cat = target_rk >> 20;
    if cat == 8 && ((target_rk >> 16) & 0xF) == 12 {
        return false;
    }
    for c1_raw in 0..51u8 {
        if (dead_mask & (1u64 << (c1_raw as u32))) != 0 {
            continue;
        }
        let c1 = Card(c1_raw);
        for c2_raw in (c1_raw + 1)..52u8 {
            if (dead_mask & (1u64 << (c2_raw as u32))) != 0 {
                continue;
            }
            if let Some(rk) = eval_nlh_7([c1, Card(c2_raw)], board) {
                if rk > target_rk {
                    return true;
                }
            }
        }
    }
    false
}

/// Returns `true` iff at least one hidden 2-card holding outside `dead_mask`
/// evaluates strictly weaker than `target_rk` on `board` (`min_rank >= eval_5(board)`).
pub fn can_any_hidden_hand_lose_to(board: [Card; 5], dead_mask: u64, target_rk: u32) -> bool {
    if target_rk <= eval_5(board) {
        return false;
    }
    for c1_raw in 0..51u8 {
        if (dead_mask & (1u64 << (c1_raw as u32))) != 0 {
            continue;
        }
        let c1 = Card(c1_raw);
        for c2_raw in (c1_raw + 1)..52u8 {
            if (dead_mask & (1u64 << (c2_raw as u32))) != 0 {
                continue;
            }
            if let Some(rk) = eval_nlh_7([c1, Card(c2_raw)], board) {
                if rk < target_rk {
                    return true;
                }
            }
        }
    }
    false
}

/// Computes single-board NLH showdown ranks + dead-card mask for canonicalize and parsers.
pub fn compute_nlh_showdown_context(
    game_type: crate::GameType,
    seats: &[crate::RawSeat],
    boards: &crate::BoardSet,
    is_multi_board: bool,
) -> Option<NlhShowdownContext> {
    if game_type != crate::GameType::Nlh
        || is_multi_board
        || boards.num_boards > 1
        || boards.lens[1] != 0
        || boards.lens[0] != 5
    {
        return None;
    }
    let board = boards.boards[0];
    let mut dead_mask: u64 = 0;
    for c in board {
        if !c.is_valid() {
            return None;
        }
        let bit = 1u64 << (c.0 as u32);
        if (dead_mask & bit) != 0 {
            return None;
        }
        dead_mask |= bit;
    }
    for s in seats {
        let len = (s.hole_cards.len as usize).min(6);
        for idx in 0..len {
            let c = s.hole_cards.cards[idx];
            if c.is_valid() {
                dead_mask |= 1u64 << (c.0 as u32);
            }
        }
    }
    let board_rk = eval_5(board);
    let forced_board_tie = !can_any_hidden_hand_beat(board, dead_mask, board_rk);
    let partial_cards: Vec<Option<Card>> = seats
        .iter()
        .map(|s| {
            if s.hole_cards.len == 1 && s.hole_cards.cards[0].is_valid() {
                Some(s.hole_cards.cards[0])
            } else {
                None
            }
        })
        .collect();
    let ranks: Vec<Option<u32>> = seats
        .iter()
        .map(|s| {
            if s.hole_cards.len == 2 {
                eval_nlh_7([s.hole_cards.cards[0], s.hole_cards.cards[1]], board)
            } else if s.hole_cards.len == 1 && s.hole_cards.cards[0].is_valid() {
                one_card_rank_bounds(s.hole_cards.cards[0], board, dead_mask)
                    .and_then(|(lo, hi)| (lo == hi).then_some(lo))
            } else if s.hole_cards.len == 0 && forced_board_tie {
                Some(board_rk)
            } else {
                None
            }
        })
        .collect();
    let _ = forced_board_tie;
    Some(NlhShowdownContext {
        ranks,
        partial_cards,
        board,
        dead_mask,
    })
}

/// Computes single-board NLH, Short Deck, or PLO showdown ranks for cashout reconciliation (`None` for unsupported/multi-board/incomplete).
pub fn compute_showdown_ranks_for_cashout(
    game_type: crate::GameType,
    seats: &[crate::RawSeat],
    boards: &crate::BoardSet,
    is_multi_board: bool,
    nlh_ctx: Option<&NlhShowdownContext>,
) -> Option<Vec<Option<u32>>> {
    if let Some(ctx) = nlh_ctx {
        return Some(ctx.ranks.clone());
    }
    if game_type == crate::GameType::ShortDeck {
        if is_multi_board
            || boards.num_boards > 1
            || boards.lens[1] != 0
            || boards.lens[0] != 5
        {
            return None;
        }
        let board = boards.boards[0];
        let mut board_mask = 0u64;
        for c in board {
            if !c.is_valid() || c.rank() < 4 {
                return None;
            }
            let bit = 1u64 << (c.0 as u32);
            if (board_mask & bit) != 0 {
                return None;
            }
            board_mask |= bit;
        }
        let ranks = seats
            .iter()
            .map(|s| {
                if s.hole_cards.len == 2 {
                    eval_short_deck_7([s.hole_cards.cards[0], s.hole_cards.cards[1]], board)
                } else {
                    None
                }
            })
            .collect();
        return Some(ranks);
    }
    if !matches!(
        game_type,
        crate::GameType::Plo4 | crate::GameType::Plo5 | crate::GameType::Plo6
    ) || is_multi_board
        || boards.num_boards > 1
        || boards.lens[1] != 0
        || boards.lens[0] != 5
    {
        return None;
    }
    let board = boards.boards[0];
    let mut board_mask = 0u64;
    for c in board {
        if !c.is_valid() {
            return None;
        }
        let bit = 1u64 << (c.0 as u32);
        if (board_mask & bit) != 0 {
            return None;
        }
        board_mask |= bit;
    }
    let ranks = seats
        .iter()
        .map(|s| {
            if s.hole_cards.len >= 4 {
                eval_plo_hand(s.hole_cards.as_slice(), board)
            } else {
                None
            }
        })
        .collect();
    Some(ranks)
}

fn infer_odd_chip_quantum(
    eff_g: &[i128],
    w_seats: &[usize],
    collected: &[Units],
    explicit: &[[Units; MAX_EXACT_LAYERS]],
    fees_nn: i128,
    n_layers: usize,
    chip_tolerance: Units,
    is_chip_currency: bool,
) -> i128 {
    let all_mult = |m: i128| -> bool {
        (fees_nn % m == 0)
            && eff_g[..n_layers].iter().all(|&g| g % m == 0)
            && w_seats.iter().all(|&s| {
                (collected[s] as i128) % m == 0
                    && (0..n_layers).all(|r| (explicit[s][r] as i128) % m == 0)
            })
    };
    let unit_scale_i = crate::UNIT_SCALE as i128;
    if (is_chip_currency || chip_tolerance >= crate::UNIT_SCALE) && all_mult(unit_scale_i) {
        unit_scale_i
    } else if all_mult(100) {
        100
    } else if all_mult(10) {
        10
    } else {
        1
    }
}

fn verify_fixed_net_assignment(
    n_layers: usize,
    net_g: &[i128],
    subsets: &[u32],
    w_seats: &[usize],
    collected: &[Units],
    explicit: &[[Units; MAX_EXACT_LAYERS]],
    fees: Units,
    splash_dropped: Units,
    chip_tolerance: Units,
    is_chip_currency: bool,
) -> bool {
    if fees == 0 {
        let total_collected: i128 = w_seats.iter().map(|&s| collected[s] as i128).sum();
        let total_net: i128 = net_g[..n_layers].iter().copied().sum();
        let diff = total_collected - total_net;
        if splash_dropped == 0 {
            if diff != 0 {
                return false;
            }
        } else if diff.abs() > chip_tolerance as i128 || net_g[0] + diff < 0 {
            return false;
        }
        let k_w = w_seats.len();
        if k_w > 32 || n_layers > MAX_EXACT_LAYERS {
            return false;
        }
        let mut adj_net = [0i128; MAX_EXACT_LAYERS];
        for r in 0..n_layers {
            adj_net[r] = net_g[r];
        }
        if n_layers > 0 && splash_dropped > 0 {
            adj_net[0] += diff;
        }
        let q: i128 = infer_odd_chip_quantum(
            &adj_net[..n_layers],
            w_seats,
            collected,
            explicit,
            0,
            n_layers,
            chip_tolerance,
            is_chip_currency,
        );

        let mut lo = [0i128; MAX_EXACT_LAYERS];
        let mut hi = [0i128; MAX_EXACT_LAYERS];
        let mut rem = [0usize; MAX_EXACT_LAYERS];
        for r in 0..n_layers {
            let kr = subsets[r].count_ones() as i128;
            if kr == 0 {
                if adj_net[r] != 0 {
                    return false;
                }
                continue;
            }
            if adj_net[r] < 0 {
                return false;
            }
            let total_q = adj_net[r] / q;
            let base_q = total_q / kr;
            let rem_q = (total_q % kr) as usize;
            lo[r] = base_q * q;
            hi[r] = lo[r] + if rem_q > 0 { q } else { 0 };
            rem[r] = rem_q;
        }

        let mut need = [0usize; 32];
        let mut layer_explicit_sum = [0i128; MAX_EXACT_LAYERS];
        let mut odd_free_mask = [0u32; MAX_EXACT_LAYERS];
        let mut odd_layers_for_w = [0usize; 32];

        // Pass 1: validate explicit per-layer payouts and reserve all pinned odd quanta from `rem[r]`
        // across every winner before collecting free untagged odd-quantum slots in Pass 2.
        for (wi, &s) in w_seats.iter().enumerate() {
            let mut sum_lo_s: i128 = 0;
            let mut exp_sum_s: i128 = 0;
            let mut untagged_lo_s: i128 = 0;
            for r in 0..n_layers {
                let in_layer = (subsets[r] & (1u32 << s)) != 0;
                let ex = explicit[s][r] as i128;
                if ex > 0 {
                    if !in_layer || ex > hi[r] {
                        return false;
                    }
                    exp_sum_s += ex;
                    layer_explicit_sum[r] += ex;
                }
                if in_layer {
                    sum_lo_s += lo[r];
                    if ex == 0 {
                        untagged_lo_s += lo[r];
                    }
                }
            }
            let col_s = collected[s] as i128;
            if col_s < sum_lo_s || (col_s - sum_lo_s) % q != 0 {
                return false;
            }
            if exp_sum_s > col_s || (col_s - exp_sum_s) < untagged_lo_s {
                return false;
            }
            let mut w_need = ((col_s - sum_lo_s) / q) as usize;
            for r in 0..n_layers {
                let in_layer = (subsets[r] & (1u32 << s)) != 0;
                if !in_layer {
                    continue;
                }
                let ex = explicit[s][r] as i128;
                if ex > 0 {
                    if ex == lo[r] {
                        // Explicit floor share: pinned to 0 odd quanta on layer r.
                    } else if hi[r] > lo[r] && ex == hi[r] {
                        if w_need == 0 || rem[r] == 0 {
                            return false;
                        }
                        w_need -= 1;
                        rem[r] -= 1;
                    } else {
                        return false;
                    }
                }
            }
            need[wi] = w_need;
        }

        // Pass 2 (order-independent across winners): bind remaining `rem[r]` to untagged winner layers.
        for (wi, &s) in w_seats.iter().enumerate() {
            for r in 0..n_layers {
                let in_layer = (subsets[r] & (1u32 << s)) != 0;
                if in_layer && explicit[s][r] == 0 && rem[r] > 0 {
                    odd_free_mask[r] |= 1u32 << wi;
                    odd_layers_for_w[wi] += 1;
                }
            }
            if need[wi] > odd_layers_for_w[wi] {
                return false;
            }
        }
        for r in 0..n_layers {
            if layer_explicit_sum[r] > adj_net[r] {
                return false;
            }
            if rem[r] > (odd_free_mask[r].count_ones() as usize) {
                return false;
            }
        }

        let sum_need: usize = need[..k_w].iter().sum();
        let sum_rem: usize = rem[..n_layers].iter().sum();
        if sum_need != sum_rem {
            return false;
        }
        if sum_need == 0 {
            return true;
        }
        let v_cnt = 2 + k_w + n_layers;
        if v_cnt > MAX_FLOW_V {
            return false;
        }
        let mut cap = [[0i32; MAX_FLOW_V]; MAX_FLOW_V];
        for wi in 0..k_w {
            if need[wi] > 0 {
                if need[wi] > n_layers {
                    return false;
                }
                cap[0][2 + wi] = need[wi] as i32;
            }
        }
        for r in 0..n_layers {
            if rem[r] > 0 {
                cap[2 + k_w + r][1] = rem[r] as i32;
                let mut m = odd_free_mask[r];
                while m != 0 {
                    let wi = m.trailing_zeros() as usize;
                    m &= m - 1;
                    if need[wi] > 0 {
                        cap[2 + wi][2 + k_w + r] = 1;
                    }
                }
            }
        }
        return max_flow_small(v_cnt, &mut cap) == (sum_need as i32);
    }

    let mut has_split = false;
    let eff_tol: i128 = infer_odd_chip_quantum(
        net_g,
        w_seats,
        collected,
        explicit,
        fees.max(0) as i128,
        n_layers,
        chip_tolerance,
        is_chip_currency,
    )
    .min(chip_tolerance.max(1) as i128);
    let mut layer_tols = [0i128; MAX_EXACT_LAYERS];
    let mut shares = [0i128; MAX_EXACT_LAYERS];
    let mut raked_layers = 0i128;
    for r in 0..n_layers {
        let kr = subsets[r].count_ones() as i128;
        if kr <= 0 {
            if net_g[r] > eff_tol {
                return false;
            }
            continue;
        }
        if kr >= 2 {
            has_split = true;
        }
        shares[r] = net_g[r] / kr;
        let split_or_splash = kr >= 2 || (r == 0 && splash_dropped > 0);
        let raked_hint = fees > 0;
        if raked_hint {
            raked_layers += 1;
        }
        layer_tols[r] = if split_or_splash || raked_hint {
            eff_tol
        } else {
            0
        };
    }

    let mut total_collected: i128 = 0;
    let mut total_net: i128 = 0;
    for r in 0..n_layers {
        total_net += net_g[r];
    }
    for &s in w_seats {
        let mut exp_s: i128 = 0;
        let mut seat_tol: i128 = 0;
        let mut exp_sum_s: i128 = 0;
        let mut w_mask_s = 0u32;
        let mut e_mask_s = 0u32;
        for r in 0..n_layers {
            let in_layer = (subsets[r] & (1u32 << s)) != 0;
            let ex = explicit[s][r] as i128;
            if ex > 0 {
                if !in_layer {
                    return false;
                }
                e_mask_s |= 1u32 << r;
                exp_sum_s += ex;
                if ex > shares[r] + layer_tols[r] {
                    return false;
                }
            }
            if in_layer {
                w_mask_s |= 1u32 << r;
                exp_s += shares[r];
                seat_tol += layer_tols[r];
            }
        }
        let col_s = collected[s] as i128;
        total_collected += col_s;
        if (col_s - exp_s).abs() > seat_tol {
            return false;
        }
        if exp_sum_s == col_s && e_mask_s == w_mask_s {
            for r in 0..n_layers {
                let ex = explicit[s][r] as i128;
                if ex > 0 && (ex - shares[r]).abs() > layer_tols[r] {
                    return false;
                }
            }
        }
    }

    if splash_dropped == 0 {
        if total_collected > total_net {
            return false;
        }
        if !has_split {
            return total_collected == total_net;
        }
        if n_layers == 1 {
            let k0 = subsets[0].count_ones() as i128;
            let q = infer_odd_chip_quantum(
                net_g,
                w_seats,
                collected,
                explicit,
                fees.max(0) as i128,
                n_layers,
                chip_tolerance,
                is_chip_currency,
            )
            .max(1);
            if k0 >= 2 && ((total_net / q) % k0) == 0 && total_collected != total_net {
                return false;
            }
        }
    }
    let global_tol: i128 = if has_split || splash_dropped > 0 || fees > 0 {
        let mul = (raked_layers.max(1)).max(if has_split { 1 } else { 0 });
        eff_tol * mul
    } else {
        0
    };
    (total_collected - total_net).abs() <= global_tol
}

fn verify_two_layer_raked_interval(
    eff_g: &[i128; MAX_EXACT_LAYERS],
    subsets: &[u32; MAX_EXACT_LAYERS],
    w_seats: &[usize],
    collected: &[Units],
    explicit: &[[Units; MAX_EXACT_LAYERS]],
    fees: Units,
    splash_dropped: Units,
    split_q: i128,
) -> bool {
    let total_gross = eff_g[0] + eff_g[1];
    let fees_nn = fees.max(0) as i128;
    let total_net = (total_gross - fees_nn).max(0);
    let mut n0_min = (eff_g[0] - fees_nn).max(0);
    let mut n0_max = eff_g[0];
    if n0_min > n0_max {
        return false;
    }

    let k0 = subsets[0].count_ones() as i128;
    let k1 = subsets[1].count_ones() as i128;
    if k0 <= 0 || k1 <= 0 {
        return false;
    }
    let splash_tol0 = if splash_dropped > 0
        && split_q > 0
        && ((eff_g[0] % split_q) != 0 || (fees_nn % split_q) != 0)
    {
        split_q
    } else {
        0
    };
    let mut seat_all_explicit = [false; 32];
    for &s in w_seats {
        let mut exp_sum = 0i128;
        let mut w_mask_s = 0u32;
        let mut e_mask_s = 0u32;
        for r in 0..2 {
            if (subsets[r] & (1u32 << s)) != 0 {
                w_mask_s |= 1u32 << r;
            }
            if explicit[s][r] > 0 {
                e_mask_s |= 1u32 << r;
                exp_sum += explicit[s][r] as i128;
            }
        }
        if e_mask_s == w_mask_s && exp_sum == collected[s] as i128 {
            seat_all_explicit[s] = true;
        }
    }

    for r in 0..2 {
        let kr = if r == 0 { k0 } else { k1 };
        let splash_tol_r = if r == 0 { splash_tol0 } else { 0 };
        let mut exp_min = i128::MAX;
        let mut exp_max = i128::MIN;
        let mut exp_cnt = 0i128;
        let mut exp_sum = 0i128;
        let mut all_exp_full = true;
        for &s in w_seats {
            let ex = explicit[s][r] as i128;
            if ex > 0 {
                if (subsets[r] & (1u32 << s)) == 0 {
                    return false;
                }
                exp_cnt += 1;
                exp_sum += ex;
                exp_min = exp_min.min(ex);
                exp_max = exp_max.max(ex);
                if !seat_all_explicit[s] {
                    all_exp_full = false;
                }
            }
        }
        if exp_cnt >= 2 && exp_max > exp_min + split_q + 2 * splash_tol_r {
            return false;
        }
        if exp_cnt == kr {
            if r == 0 {
                n0_min = n0_min.max((exp_sum - splash_tol_r).max(0));
                if all_exp_full {
                    n0_max = n0_max.min(exp_sum + splash_tol_r);
                }
            } else {
                let n1_lo = (exp_sum - splash_tol_r).max(0);
                n0_max = n0_max.min(total_net - n1_lo);
                if all_exp_full {
                    let n1_hi = (exp_sum + splash_tol_r).min(eff_g[1]);
                    n0_min = n0_min.max((total_net - n1_hi).max(0));
                }
            }
            if n0_min > n0_max {
                return false;
            }
        }
    }

    let intersect_linear = |lo_b: &mut i128,
                            hi_b: &mut i128,
                            coeff: i128,
                            cst: i128,
                            min_rhs: i128,
                            max_rhs: i128|
     -> bool {
        if min_rhs > max_rhs {
            return false;
        }
        if coeff == 0 {
            return cst >= min_rhs && cst <= max_rhs;
        }
        if coeff > 0 {
            let a = min_rhs - cst;
            let b = max_rhs - cst;
            let c_lo = a.div_euclid(coeff) + i128::from(a.rem_euclid(coeff) != 0);
            let c_hi = b.div_euclid(coeff);
            *lo_b = (*lo_b).max(c_lo);
            *hi_b = (*hi_b).min(c_hi);
        } else {
            let pos = -coeff;
            let a = cst - max_rhs;
            let b = cst - min_rhs;
            let c_lo = a.div_euclid(pos) + i128::from(a.rem_euclid(pos) != 0);
            let c_hi = b.div_euclid(pos);
            *lo_b = (*lo_b).max(c_lo);
            *hi_b = (*hi_b).min(c_hi);
        }
        *lo_b <= *hi_b
    };

    let denom = k0 * k1;
    let slack_pair = ((k0 - 1) + (k1 - 1)) * split_q;
    let same_two_aligned = splash_dropped == 0
        && subsets[0] == subsets[1]
        && k0 >= 2
        && split_q > 0
        && (fees_nn % split_q == 0)
        && (eff_g[0] % split_q == 0)
        && (eff_g[1] % split_q == 0)
        && w_seats.iter().all(|&s| (collected[s] as i128) % split_q == 0);
    let eff_odd_two = if same_two_aligned {
        let gross_indiv = i128::from((eff_g[0] % (k0 * split_q)) != 0)
            + i128::from((eff_g[1] % (k0 * split_q)) != 0);
        let eff_odd = 2i128.min(gross_indiv + (fees_nn / split_q));
        let mut cmin = i128::MAX;
        let mut cmax = i128::MIN;
        for &s in w_seats {
            if (subsets[0] & (1u32 << s)) != 0 {
                let c = collected[s] as i128;
                cmin = cmin.min(c);
                cmax = cmax.max(c);
            }
        }
        if (cmax - cmin) > eff_odd * split_q {
            return false;
        }
        Some(eff_odd)
    } else {
        None
    };

    for &s in w_seats {
        let in0 = (subsets[0] & (1u32 << s)) != 0;
        let in1 = (subsets[1] & (1u32 << s)) != 0;
        let seat_splash_tol = if in0 { splash_tol0 } else { 0 };
        let coeff = (if in0 { k1 } else { 0 }) - (if in1 { k0 } else { 0 });
        let cst = if in1 { k0 * total_net } else { 0 };
        let col_s = collected[s] as i128;
        let slack_rhs = if let Some(eff_odd) = eff_odd_two.filter(|_| in0 && in1) {
            eff_odd * (k0 - 1) * k0 * split_q
        } else {
            let slack = ((if in0 { k0 - 1 } else { 0 }) * k1 + (if in1 { k1 - 1 } else { 0 }) * k0)
                * split_q;
            slack.max(slack_pair)
        };
        let min_rhs = (col_s - seat_splash_tol) * denom - slack_rhs;
        let max_rhs = (col_s + seat_splash_tol) * denom + slack_rhs;
        if !intersect_linear(&mut n0_min, &mut n0_max, coeff, cst, min_rhs, max_rhs) {
            return false;
        }

        let ex0 = explicit[s][0] as i128;
        if ex0 > 0 {
            if !in0 {
                return false;
            }
            let min_n0_ex = ((ex0 - splash_tol0).max(0)) * k0 - (k0 - 1) * split_q;
            if !intersect_linear(&mut n0_min, &mut n0_max, 1, 0, min_n0_ex, eff_g[0]) {
                return false;
            }
            if seat_all_explicit[s] {
                let max_n0_ex = (ex0 + splash_tol0) * k0 + (k0 - 1) * split_q;
                if !intersect_linear(&mut n0_min, &mut n0_max, 1, 0, min_n0_ex, max_n0_ex) {
                    return false;
                }
            }
        }
        let ex1 = explicit[s][1] as i128;
        if ex1 > 0 {
            if !in1 {
                return false;
            }
            let min_n1_ex = ex1 * k1 - (k1 - 1) * split_q;
            if !intersect_linear(&mut n0_min, &mut n0_max, -1, total_net, min_n1_ex, eff_g[1]) {
                return false;
            }
            if seat_all_explicit[s] {
                let max_n1_ex = ex1 * k1 + (k1 - 1) * split_q;
                if !intersect_linear(&mut n0_min, &mut n0_max, -1, total_net, min_n1_ex, max_n1_ex) {
                    return false;
                }
            }
        }
    }

    let total_col: i128 = w_seats.iter().map(|&s| collected[s] as i128).sum();
    let global_tol = if k0 >= 2 || k1 >= 2 || splash_dropped > 0 {
        split_q * 2
    } else {
        0
    };
    (total_col - total_net).abs() <= global_tol
}

#[allow(clippy::too_many_arguments)]
fn verify_multi_layer_raked_laminar(
    n_layers: usize,
    eff_g: &[i128; MAX_EXACT_LAYERS],
    partial_net: Option<&[Option<i128>; MAX_EXACT_LAYERS]>,
    subsets: &[u32; MAX_EXACT_LAYERS],
    w_seats: &[usize],
    collected: &[Units],
    explicit: &[[Units; MAX_EXACT_LAYERS]],
    fees: Units,
    splash_dropped: Units,
    split_q: i128,
) -> Option<bool> {
    const Q: i128 = 2520; // lcm(1..=10)
    let fees_nn = fees.max(0) as i128;
    let total_gross: i128 = eff_g[..n_layers].iter().sum();
    let total_net: i128 = (total_gross - fees_nn).max(0);
    let total_collected: i128 = w_seats.iter().map(|&s| collected[s] as i128).sum();

    // Track seats whose entire collected total equals explicit pot tags across their exact won layers.
    let mut seat_all_explicit = [false; 32];
    for &s in w_seats {
        let mut exp_sum = 0i128;
        let mut w_mask_s = 0u32;
        let mut e_mask_s = 0u32;
        for r in 0..n_layers {
            if (subsets[r] & (1u32 << s)) != 0 {
                w_mask_s |= 1u32 << r;
            }
            if explicit[s][r] > 0 {
                e_mask_s |= 1u32 << r;
                exp_sum += explicit[s][r] as i128;
            }
        }
        if e_mask_s == w_mask_s && exp_sum == collected[s] as i128 {
            seat_all_explicit[s] = true;
        }
    }

    struct SuperLayer {
        winners: u32,
        k: i128,
        gross: i128,
        pinned_net: i128,
        unpinned_gross: i128,
        net_lo: i128,
        net_hi: i128,
        split_layers: i128,
        gross_indiv_layers: i128,
        has_splash: bool,
        has_split_or_splash: bool,
    }

    let rem_fees_nn: i128 = if let Some(pnet) = partial_net {
        let used: i128 = (0..n_layers)
            .filter_map(|r| pnet[r].map(|v| eff_g[r] - v))
            .sum();
        (fees_nn - used).max(0)
    } else {
        fees_nn
    };

    let mut supers: Vec<SuperLayer> = Vec::with_capacity(n_layers);
    for r in 0..n_layers {
        let w = subsets[r];
        if w == 0 {
            if let Some(pnet) = partial_net {
                if let Some(v) = pnet[r] {
                    if v > 0 {
                        return Some(false);
                    }
                    continue;
                }
            }
            if eff_g[r] > rem_fees_nn {
                return Some(false);
            }
            continue;
        }
        let k = w.count_ones() as i128;
        if k <= 0 || k > 10 || (Q % k) != 0 {
            return None;
        }
        let pin_v = partial_net.and_then(|p| p[r]);
        let eff_r = pin_v.unwrap_or(eff_g[r]);
        let layer_splash = pin_v.is_none() && r == 0 && splash_dropped > 0;
        let split_or_splash = k >= 2 || layer_splash;
        let is_gross_indiv = i128::from(k >= 2 && split_q > 0 && (eff_r % (k * split_q)) != 0);
        let splash_tol = if layer_splash { split_q } else { 0 };
        let odd_slack = if k >= 2 { (k - 1) * split_q } else { 0 };
        let mut r_lo = if let Some(v) = pin_v {
            v
        } else {
            (eff_g[r] - rem_fees_nn).max(0)
        };
        let mut r_hi = eff_r;
        let mut exp_min_r = i128::MAX;
        let mut exp_max_r = i128::MIN;
        let mut exp_cnt_r = 0i128;
        let mut exp_sum_r = 0i128;
        let mut all_exp_full = true;
        for &s in w_seats {
            let ex = explicit[s][r] as i128;
            if ex > 0 {
                if (w & (1u32 << s)) == 0 {
                    return Some(false);
                }
                exp_cnt_r += 1;
                exp_sum_r += ex;
                exp_min_r = exp_min_r.min(ex);
                exp_max_r = exp_max_r.max(ex);
                if !seat_all_explicit[s] {
                    all_exp_full = false;
                }
                r_lo = r_lo.max(k * (ex - splash_tol).max(0) - odd_slack);
                if seat_all_explicit[s] {
                    r_hi = r_hi.min(k * (ex + splash_tol) + odd_slack);
                }
            }
        }
        if exp_cnt_r >= 2 && exp_max_r > exp_min_r + split_q + 2 * splash_tol {
            return Some(false);
        }
        if exp_cnt_r == k && all_exp_full && !layer_splash && exp_cnt_r >= 2 && split_q > 0
            && (exp_sum_r % (k * split_q)) == 0 && exp_max_r > exp_min_r
        {
            return Some(false);
        }
        if exp_cnt_r == k {
            r_lo = r_lo.max((exp_sum_r - splash_tol).max(0));
            if all_exp_full {
                r_hi = r_hi.min(exp_sum_r + splash_tol);
            }
        }
        if r_lo > r_hi {
            return Some(false);
        }
        if let Some(existing) = supers.iter_mut().find(|g| g.winners == w) {
            existing.gross += eff_r;
            existing.pinned_net += pin_v.unwrap_or(0);
            if pin_v.is_none() {
                existing.unpinned_gross += eff_g[r];
            }
            existing.net_lo += r_lo;
            existing.net_hi += r_hi;
            existing.split_layers += i128::from(k >= 2);
            existing.gross_indiv_layers += is_gross_indiv;
            existing.has_splash |= layer_splash;
            existing.has_split_or_splash |= split_or_splash;
        } else {
            supers.push(SuperLayer {
                winners: w,
                k,
                gross: eff_r,
                pinned_net: pin_v.unwrap_or(0),
                unpinned_gross: if pin_v.is_none() { eff_g[r] } else { 0 },
                net_lo: r_lo,
                net_hi: r_hi,
                split_layers: i128::from(k >= 2),
                gross_indiv_layers: is_gross_indiv,
                has_splash: layer_splash,
                has_split_or_splash: split_or_splash,
            });
        }
    }

    let p = supers.len();
    for g in &mut supers {
        let min_by_rem_fees = g.pinned_net + (g.unpinned_gross - rem_fees_nn).max(0);
        g.net_lo = g.net_lo.max(min_by_rem_fees);
        g.net_hi = g.net_hi.min(g.gross);
        if g.net_lo > g.net_hi {
            return Some(false);
        }
    }

    // Verify laminar family (every pair is disjoint or nested) and build parent forest.
    for i in 0..p {
        for j in (i + 1)..p {
            let inter = supers[i].winners & supers[j].winners;
            if inter != 0 && inter != supers[i].winners && inter != supers[j].winners {
                return None;
            }
        }
    }

    let mut parent: Vec<Option<usize>> = vec![None; p];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); p];
    for i in 0..p {
        let mut best_p: Option<(i128, usize)> = None;
        for j in 0..p {
            if i == j {
                continue;
            }
            if supers[j].k > supers[i].k && (supers[i].winners & supers[j].winners) == supers[i].winners
            {
                if best_p.is_none_or(|(bk, _)| supers[j].k < bk) {
                    best_p = Some((supers[j].k, j));
                }
            }
        }
        if let Some((_, pj)) = best_p {
            parent[i] = Some(pj);
            children[pj].push(i);
        }
    }

    // Under weak-order on nested eligibility every tree component is a strict linear chain (`children[i].len() <= 1`).
    // If a synthetic test produced a branching laminar node, bail out to caller fallback.
    if children.iter().any(|c| c.len() > 1) {
        return None;
    }

    let mut total_min_net: i128 = 0;
    let mut total_max_net: i128 = 0;
    let mut any_split = false;
    let all_quantum_aligned = split_q > 0
        && (rem_fees_nn % split_q == 0)
        && (0..n_layers).all(|r| {
            let v = partial_net.and_then(|p| p[r]).unwrap_or(eff_g[r]);
            v % split_q == 0
        })
        && w_seats.iter().all(|&s| (collected[s] as i128) % split_q == 0);
    let max_raked_quanta = if split_q > 0 && rem_fees_nn > 0 {
        rem_fees_nn / split_q
    } else {
        0
    };
    let mut any_splash = false;
    let mut total_min_rake_q = 0i128;

    for root in 0..p {
        if parent[root].is_some() {
            continue;
        }
        let mut chain = Vec::with_capacity(p);
        let mut cur = Some(root);
        while let Some(idx) = cur {
            chain.push(idx);
            cur = children[idx].first().copied();
        }
        let m_len = chain.len();
        let mut q_per_k = vec![0i128; m_len];
        let mut share_lo_q = vec![0i128; m_len];
        let mut share_hi_q = vec![0i128; m_len];
        let mut cum_dev_q = vec![0i128; m_len];
        let mut own_cmin = vec![0i128; m_len];
        let mut own_cmax = vec![0i128; m_len];
        let mut has_own = vec![false; m_len];

        let mut acc_dev_q = 0i128;
        let mut acc_split_layers = 0i128;
        let mut acc_gross_indiv = 0i128;
        let mut acc_indiv_dev_q = 0i128;
        let mut div_split_weights: Vec<(i128, i128)> = Vec::with_capacity(m_len);
        let mut acc_splash_layers = 0i128;
        let mut chain_has_splash_prefix = false;
        let mut chain_has_split = false;
        let mut chain_min_rake_q = 0i128;
        for (pos, &gi) in chain.iter().enumerate() {
            let g = &supers[gi];
            let qk = Q / g.k;
            q_per_k[pos] = qk;
            share_lo_q[pos] = g.net_lo * qk;
            share_hi_q[pos] = g.net_hi * qk;
            if g.has_split_or_splash {
                chain_has_split = true;
                any_split = true;
                if g.split_layers > 0 && g.k >= 2 {
                    let w_split = (g.k - 1) * split_q * qk;
                    acc_split_layers += g.split_layers;
                    acc_dev_q += g.split_layers * w_split;
                    acc_gross_indiv += g.gross_indiv_layers;
                    acc_indiv_dev_q += g.gross_indiv_layers * w_split;
                    let div_cnt = (g.split_layers - g.gross_indiv_layers).max(0);
                    if div_cnt > 0 {
                        div_split_weights.push((div_cnt, w_split));
                    }
                }
                if g.has_splash {
                    acc_splash_layers += 1;
                    acc_dev_q += split_q * qk;
                    chain_has_splash_prefix = true;
                    any_splash = true;
                }
            }

            let tight_chain = all_quantum_aligned && splash_dropped == 0 && !chain_has_splash_prefix;
            let eff_dev_q = if tight_chain {
                let mut dv = acc_indiv_dev_q;
                let mut sorted_div = div_split_weights.clone();
                sorted_div.sort_unstable_by(|a, b| b.1.cmp(&a.1));
                let mut rem = max_raked_quanta;
                for (cnt, w_split) in sorted_div {
                    if rem <= 0 {
                        break;
                    }
                    let take = cnt.min(rem);
                    dv += take * w_split;
                    rem -= take;
                }
                dv
            } else {
                acc_dev_q
            };
            let eff_odd_layers = if tight_chain {
                acc_split_layers.min(acc_gross_indiv + max_raked_quanta)
            } else {
                acc_split_layers
            };
            cum_dev_q[pos] = eff_dev_q;

            let child_w = chain.get(pos + 1).map_or(0, |&ci| supers[ci].winners);
            let own = g.winners & !child_w;
            if own != 0 {
                has_own[pos] = true;
                let mut cmin = i128::MAX;
                let mut cmax = i128::MIN;
                let mut om = own;
                while om != 0 {
                    let s = om.trailing_zeros() as usize;
                    om &= om - 1;
                    let c = collected[s] as i128;
                    cmin = cmin.min(c);
                    cmax = cmax.max(c);
                }
                let max_pair_diff = eff_odd_layers * split_q + 2 * acc_splash_layers * split_q;
                if (cmax - cmin) > max_pair_diff || (cmax - cmin) * Q > 2 * eff_dev_q {
                    return Some(false);
                }
                if tight_chain && cmax > cmin {
                    let req_odd = (cmax - cmin + split_q - 1) / split_q;
                    chain_min_rake_q = chain_min_rake_q.max((req_odd - acc_gross_indiv).max(0));
                }
                own_cmin[pos] = cmin;
                own_cmax[pos] = cmax;
            }
        }
        total_min_rake_q += chain_min_rake_q;

        // Forward interval pass on exact Q-scaled cumulative per-winner winnings `U_pos`.
        let mut u_lo = vec![0i128; m_len];
        let mut u_hi = vec![0i128; m_len];
        for pos in 0..m_len {
            let prev_lo = if pos == 0 { 0 } else { u_lo[pos - 1] };
            let prev_hi = if pos == 0 { 0 } else { u_hi[pos - 1] };
            let mut lo = prev_lo + share_lo_q[pos];
            let mut hi = prev_hi + share_hi_q[pos];
            if has_own[pos] {
                let d = cum_dev_q[pos];
                lo = lo.max(own_cmax[pos] * Q - d);
                hi = hi.min(own_cmin[pos] * Q + d);
            }
            if lo > hi {
                return Some(false);
            }
            u_lo[pos] = lo;
            u_hi[pos] = hi;
        }

        // Backward propagation pass to tighten ancestors from deeper links.
        for pos in (0..m_len.saturating_sub(1)).rev() {
            u_lo[pos] = u_lo[pos].max(u_lo[pos + 1] - share_hi_q[pos + 1]);
            u_hi[pos] = u_hi[pos].min(u_hi[pos + 1] - share_lo_q[pos + 1]);
            if u_lo[pos] > u_hi[pos] {
                return Some(false);
            }
        }

        let mut chain_min_net = 0i128;
        let mut chain_max_net = 0i128;
        for pos in 0..m_len {
            let g = &supers[chain[pos]];
            let qk = q_per_k[pos];
            let prev_lo = if pos == 0 { 0 } else { u_lo[pos - 1] };
            let prev_hi = if pos == 0 { 0 } else { u_hi[pos - 1] };
            let d_lo = u_lo[pos] - prev_hi;
            let d_hi = u_hi[pos] - prev_lo;
            let c_lo = if d_lo <= 0 {
                0
            } else {
                (d_lo + qk - 1) / qk
            };
            let c_hi = d_hi.div_euclid(qk);
            let n_lo = g.net_lo.max(c_lo);
            let n_hi = g.net_hi.min(c_hi);
            if n_lo > n_hi {
                return Some(false);
            }
            chain_min_net += n_lo;
            chain_max_net += n_hi;
        }

        let mut chain_col = 0i128;
        let mut wm = supers[root].winners;
        while wm != 0 {
            let s = wm.trailing_zeros() as usize;
            wm &= wm - 1;
            chain_col += collected[s] as i128;
        }
        let chain_tol = if chain_has_split || splash_dropped > 0 {
            split_q
        } else {
            0
        };
        if chain_col < chain_min_net - chain_tol || chain_col > chain_max_net + chain_tol {
            return Some(false);
        }
        total_min_net += chain_min_net;
        total_max_net += chain_max_net;
    }

    if all_quantum_aligned && splash_dropped == 0 && !any_splash && total_min_rake_q > max_raked_quanta {
        return Some(false);
    }

    let global_tol: i128 = if any_split || splash_dropped > 0 {
        split_q * (p as i128).max(1)
    } else {
        0
    };
    if total_min_net > total_net + global_tol || total_max_net < total_net - global_tol {
        return Some(false);
    }
    Some((total_collected - total_net).abs() <= global_tol)
}

/// Tiny exact bipartite Edmonds-Karp max-flow (`src=0`, `sink=1`, up to `MAX_FLOW_V` vertices on stack).
fn max_flow_small(v_cnt: usize, cap: &mut [[i32; MAX_FLOW_V]; MAX_FLOW_V]) -> i32 {
    let mut flow = 0i32;
    let mut parent = [-1i8; MAX_FLOW_V];
    let mut queue = [0u8; MAX_FLOW_V];
    loop {
        for p in &mut parent[..v_cnt] {
            *p = -1;
        }
        parent[0] = 0;
        let mut head = 0usize;
        let mut tail = 0usize;
        queue[tail] = 0;
        tail += 1;
        while head < tail && parent[1] == -1 {
            let u = queue[head] as usize;
            head += 1;
            for v in 0..v_cnt {
                if parent[v] == -1 && cap[u][v] > 0 {
                    parent[v] = u as i8;
                    if v == 1 {
                        break;
                    }
                    queue[tail] = v as u8;
                    tail += 1;
                }
            }
        }
        if parent[1] == -1 {
            break;
        }
        let mut aug = i32::MAX;
        let mut v = 1usize;
        while v != 0 {
            let u = parent[v] as usize;
            aug = aug.min(cap[u][v]);
            v = u;
        }
        v = 1usize;
        while v != 0 {
            let u = parent[v] as usize;
            cap[u][v] -= aug;
            cap[v][u] += aug;
            v = u;
        }
        flow += aug;
    }
    flow
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum DiscreteExactResult {
    Resolved(bool),
    NotApplicable,
}

/// Exact discrete integer-quantum feasibility solver for raked laminar split-pot families
/// (covering both pure untagged and mixed explicit/untagged collections across `1..=MAX_EXACT_LAYERS` layers
/// and up to 32 seats, without rounding-interval looseness).
/// Returns `DiscreteExactResult::Resolved(true/false)` whenever all inputs are exact multiples of `split_q`,
/// `fees > 0`, and free winner sets form a laminar chain forest (`eff_g[0]` already includes `splash_dropped`);
/// returns `DiscreteExactResult::NotApplicable` only when an unaligned / branching case needs fallback.
#[allow(clippy::too_many_arguments)]
fn verify_raked_laminar_discrete_exact(
    n_layers: usize,
    eff_g: &[i128; MAX_EXACT_LAYERS],
    partial_net: Option<&[Option<i128>; MAX_EXACT_LAYERS]>,
    subsets: &[u32; MAX_EXACT_LAYERS],
    w_seats: &[usize],
    collected: &[Units],
    explicit: &[[Units; MAX_EXACT_LAYERS]],
    fees: Units,
    splash_dropped: Units,
    split_q: i128,
) -> DiscreteExactResult {
    if n_layers == 0 || n_layers > MAX_EXACT_LAYERS || w_seats.is_empty() || split_q <= 0 {
        return DiscreteExactResult::NotApplicable;
    }
    let fees_nn = fees.max(0) as i128;
    if fees_nn <= 0 || (fees_nn % split_q) != 0 {
        return DiscreteExactResult::NotApplicable;
    }
    let mut g_q = [0i128; MAX_EXACT_LAYERS];
    let mut pinned = [false; MAX_EXACT_LAYERS];
    for r in 0..n_layers {
        let pin_v = partial_net.and_then(|p| p[r]);
        pinned[r] = pin_v.is_some();
        let val = pin_v.unwrap_or(eff_g[r]);
        if val < 0 || (val % split_q) != 0 {
            return DiscreteExactResult::NotApplicable;
        }
        g_q[r] = val / split_q;
    }
    for &s in w_seats {
        let c = collected[s] as i128;
        if c < 0 || (c % split_q) != 0 {
            return DiscreteExactResult::NotApplicable;
        }
        for r in 0..n_layers {
            let ex = explicit[s][r] as i128;
            if ex < 0 || (ex % split_q) != 0 {
                return DiscreteExactResult::NotApplicable;
            }
        }
    }

    let fee_q = fees_nn / split_q;

    let mut total_gross_q = 0i128;
    let mut any_split = false;
    for r in 0..n_layers {
        total_gross_q += g_q[r];
        let kr = subsets[r].count_ones() as i128;
        if kr == 0 && g_q[r] > fee_q {
            return DiscreteExactResult::Resolved(false);
        }
        if kr >= 2 {
            any_split = true;
        }
    }

    let mut seat_c = [0i128; 32];
    let mut total_col_q = 0i128;
    for &s in w_seats {
        let cq = (collected[s] as i128) / split_q;
        seat_c[s] = cq;
        total_col_q += cq;
    }

    if splash_dropped == 0 {
        let total_net_q = total_gross_q - fee_q;
        if total_col_q > total_net_q {
            return DiscreteExactResult::Resolved(false);
        }
        let shortfall_q = total_net_q - total_col_q;
        if shortfall_q > 1 || (shortfall_q > 0 && !any_split) {
            return DiscreteExactResult::Resolved(false);
        }
        if shortfall_q > 0 {
            if n_layers == 1 {
                let k0 = subsets[0].count_ones() as i128;
                if k0 < 2 || (total_net_q % k0) == 0 {
                    return DiscreteExactResult::Resolved(false);
                }
                let fl = total_net_q / k0;
                let extra_allowed = i128::from((total_net_q % k0) > shortfall_q);
                for &s in w_seats {
                    if seat_c[s] < fl || seat_c[s] > fl + extra_allowed {
                        return DiscreteExactResult::Resolved(false);
                    }
                }
            } else {
                let all_splits_known_divisible = (0..n_layers).all(|r| {
                    let kr = subsets[r].count_ones() as i128;
                    kr < 2 || (pinned[r] && (g_q[r] % kr) == 0)
                });
                if all_splits_known_divisible {
                    return DiscreteExactResult::Resolved(false);
                }
            }
        }
    } else if total_col_q > total_gross_q || (total_col_q - (total_gross_q - fee_q)).abs() > 1 {
        return DiscreteExactResult::Resolved(false);
    }

    let mut ex_q = [[0i128; MAX_EXACT_LAYERS]; 32];
    let mut exp_mask = [0u32; MAX_EXACT_LAYERS];
    let mut exp_min = [i128::MAX; MAX_EXACT_LAYERS];
    let mut exp_max = [i128::MIN; MAX_EXACT_LAYERS];
    let mut seat_all_explicit = [false; 32];

    for &s in w_seats {
        let mut exp_sum = 0i128;
        let mut w_mask_s = 0u32;
        let mut e_mask_s = 0u32;
        for r in 0..n_layers {
            if (subsets[r] & (1u32 << s)) != 0 {
                w_mask_s |= 1u32 << r;
            }
            let eq = (explicit[s][r] as i128) / split_q;
            if eq > 0 {
                if (subsets[r] & (1u32 << s)) == 0 {
                    return DiscreteExactResult::Resolved(false);
                }
                ex_q[s][r] = eq;
                exp_mask[r] |= 1u32 << s;
                exp_min[r] = exp_min[r].min(eq);
                exp_max[r] = exp_max[r].max(eq);
                e_mask_s |= 1u32 << r;
                exp_sum += eq;
            }
        }
        if exp_sum > seat_c[s] {
            return DiscreteExactResult::Resolved(false);
        }
        if e_mask_s == w_mask_s {
            if exp_sum != seat_c[s] {
                return DiscreteExactResult::Resolved(false);
            }
            seat_all_explicit[s] = true;
        }
    }

    let mut exp_layers: Vec<usize> = Vec::with_capacity(n_layers);
    let mut free_layers: Vec<usize> = Vec::with_capacity(n_layers);
    let mut q_cands_per_exp: Vec<Vec<i128>> = Vec::with_capacity(n_layers);
    for r in 0..n_layers {
        if subsets[r] == 0 {
            continue;
        }
        if exp_mask[r] != 0 {
            if exp_max[r] - exp_min[r] > 1 {
                return DiscreteExactResult::Resolved(false);
            }
            let kr = subsets[r].count_ones() as i128;
            let gq = g_q[r] / kr;
            let mut qs = Vec::with_capacity(2);
            let q_lo = if exp_mask[r] == subsets[r] && exp_max[r] == exp_min[r] {
                exp_min[r]
            } else {
                (exp_max[r] - 1).max(0)
            };
            let q_hi = exp_min[r].min(gq);
            for q_val in q_lo..=q_hi {
                let mut ok = true;
                let mut wm = exp_mask[r];
                let mut exp_odd = 0i128;
                while wm != 0 {
                    let s = wm.trailing_zeros() as usize;
                    wm &= wm - 1;
                    let b = ex_q[s][r] - q_val;
                    if b != 0 && b != 1 {
                        ok = false;
                        break;
                    }
                    exp_odd += b;
                }
                if !ok {
                    continue;
                }
                let layer_cap = if q_val < gq { kr - 1 } else { g_q[r] % kr };
                if exp_odd <= layer_cap && (exp_mask[r] != subsets[r] || exp_odd < kr) {
                    qs.push(q_val);
                }
            }
            if qs.is_empty() {
                return DiscreteExactResult::Resolved(false);
            }
            exp_layers.push(r);
            q_cands_per_exp.push(qs);
        } else {
            free_layers.push(r);
        }
    }

    #[derive(Clone)]
    struct FreeSuper {
        winners: u32,
        k: i128,
        layer_indices: Vec<usize>,
        q_max: i128,
        m_split: i128,
        gross_q: i128,
    }

    let mut supers: Vec<FreeSuper> = Vec::with_capacity(free_layers.len());
    for &r in &free_layers {
        let w = subsets[r];
        let k = w.count_ones() as i128;
        let gq = g_q[r] / k;
        let ms = i128::from(k >= 2);
        if let Some(ex) = supers.iter_mut().find(|g| g.winners == w) {
            ex.layer_indices.push(r);
            ex.q_max += gq;
            ex.m_split += ms;
            ex.gross_q += g_q[r];
        } else {
            supers.push(FreeSuper {
                winners: w,
                k,
                layer_indices: vec![r],
                q_max: gq,
                m_split: ms,
                gross_q: g_q[r],
            });
        }
    }

    let p_cnt = supers.len();
    for i in 0..p_cnt {
        for j in (i + 1)..p_cnt {
            let inter = supers[i].winners & supers[j].winners;
            if inter != 0 && inter != supers[i].winners && inter != supers[j].winners {
                return DiscreteExactResult::NotApplicable;
            }
        }
    }

    let mut parent: Vec<Option<usize>> = vec![None; p_cnt];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); p_cnt];
    for i in 0..p_cnt {
        let mut best_p: Option<(i128, usize)> = None;
        for j in 0..p_cnt {
            if i != j
                && supers[j].k > supers[i].k
                && (supers[i].winners & supers[j].winners) == supers[i].winners
                && best_p.is_none_or(|(bk, _)| supers[j].k < bk)
            {
                best_p = Some((supers[j].k, j));
            }
        }
        if let Some((_, pj)) = best_p {
            parent[i] = Some(pj);
            children[pj].push(i);
        }
    }
    if children.iter().any(|c| c.len() > 1) {
        return DiscreteExactResult::NotApplicable;
    }

    let mut chains: Vec<Vec<usize>> = Vec::with_capacity(p_cnt);
    for root in 0..p_cnt {
        if parent[root].is_some() {
            continue;
        }
        let mut chain = Vec::with_capacity(p_cnt);
        let mut cur = Some(root);
        while let Some(idx) = cur {
            chain.push(idx);
            cur = children[idx].first().copied();
        }
        chains.push(chain);
    }

    #[derive(Clone, Copy)]
    struct FixedExpNode {
        untagged_mask: u32,
        free_cap: i32,
    }

    let mut seat_idx_map = [0u8; 32];
    let kw = w_seats.len();
    if kw > 32 {
        return DiscreteExactResult::NotApplicable;
    }
    for (wi, &s) in w_seats.iter().enumerate() {
        seat_idx_map[s] = wi as u8;
    }

    let check_flow_for = |d_need: &[i128; 32],
                          free_layer_caps: &[(usize, u32, i32)],
                          fixed_nodes: &[FixedExpNode]|
     -> bool {
        let r_cnt = free_layer_caps.len() + fixed_nodes.len();
        let v_cnt = 2 + kw + r_cnt;
        if v_cnt > MAX_FLOW_V {
            return false;
        }
        let mut total_need = 0i32;
        let mut total_cap = 0i32;
        let mut cap = [[0i32; MAX_FLOW_V]; MAX_FLOW_V];
        for (wi, &s) in w_seats.iter().enumerate() {
            let d = d_need[s];
            if d < 0 || d > (MAX_EXACT_LAYERS as i128) {
                return false;
            }
            if d > 0 {
                cap[0][2 + wi] = d as i32;
                total_need += d as i32;
            }
        }
        if total_need == 0 {
            return true;
        }
        for (li, &(_, wmask, lcap)) in free_layer_caps.iter().enumerate() {
            if lcap <= 0 {
                continue;
            }
            let r_node = 2 + kw + li;
            cap[r_node][1] = lcap;
            total_cap += lcap;
            let mut wm = wmask;
            while wm != 0 {
                let s = wm.trailing_zeros() as usize;
                wm &= wm - 1;
                if d_need[s] > 0 {
                    let wi = seat_idx_map[s] as usize;
                    cap[2 + wi][r_node] = 1;
                }
            }
        }
        let base_fn = 2 + kw + free_layer_caps.len();
        for (fi, fnode) in fixed_nodes.iter().enumerate() {
            if fnode.free_cap <= 0 {
                continue;
            }
            let r_node = base_fn + fi;
            cap[r_node][1] = fnode.free_cap;
            total_cap += fnode.free_cap;
            let mut wm = fnode.untagged_mask;
            while wm != 0 {
                let s = wm.trailing_zeros() as usize;
                wm &= wm - 1;
                if d_need[s] > 0 {
                    let wi = seat_idx_map[s] as usize;
                    cap[2 + wi][r_node] = 1;
                }
            }
        }
        if total_need > total_cap {
            return false;
        }
        max_flow_small(v_cnt, &mut cap) == total_need
    };

    let solve_for_c_rem = |c_rem: &[i128; 32],
                           exp_untagged_cnt: &[i128; 32],
                           fixed_nodes: &[FixedExpNode],
                           budget: &mut usize|
     -> Option<bool> {
        let fixed_cap_sum: i128 = fixed_nodes.iter().map(|n| n.free_cap as i128).sum();
        if chains.is_empty() {
            let mut free_caps = Vec::new();
            for &s in w_seats {
                if c_rem[s] < 0 || c_rem[s] > exp_untagged_cnt[s] {
                    return Some(false);
                }
            }
            let d_sum: i128 = w_seats.iter().map(|&s| c_rem[s]).sum();
            if d_sum > fixed_cap_sum {
                return Some(false);
            }
            return Some(check_flow_for(c_rem, &mut free_caps[..], fixed_nodes));
        }

        let mut free_w_union = 0u32;
        for c in &chains {
            free_w_union |= supers[c[0]].winners;
        }
        for &s in w_seats {
            if (free_w_union & (1u32 << s)) == 0
                && (c_rem[s] < 0 || c_rem[s] > exp_untagged_cnt[s])
            {
                return Some(false);
            }
        }

        #[derive(Clone)]
        struct ChainStepInfo {
            own_mask: u32,
            q_max: i128,
            pinned_q_min: i128,
            p_lo: i128,
            p_hi: i128,
            upgradable_cnt: i128,
            layer_g: Vec<(usize, i128, i128, i128)>, // (r, gq, gr, k)
        }

        let mut chain_infos: Vec<Vec<ChainStepInfo>> = Vec::with_capacity(chains.len());
        for chain in &chains {
            let h = chain.len();
            let mut steps = Vec::with_capacity(h);
            let mut cum_split = 0i128;
            let mut suf_gross = 0i128;
            let mut c_col = 0i128;
            for &gi in chain {
                suf_gross += supers[gi].gross_q;
            }
            for (pos, &gi) in chain.iter().enumerate() {
                let g = &supers[gi];
                cum_split += g.m_split;
                let child_w = chain.get(pos + 1).map_or(0, |&ci| supers[ci].winners);
                let own_mask = g.winners & !child_w;
                let mut lo = 0i128;
                let mut hi = i128::MAX;
                let mut om = own_mask;
                while om != 0 {
                    let s = om.trailing_zeros() as usize;
                    om &= om - 1;
                    c_col += c_rem[s];
                    lo = lo.max(c_rem[s] - cum_split - exp_untagged_cnt[s]);
                    hi = hi.min(c_rem[s]);
                }
                if lo > hi {
                    return Some(false);
                }
                let mut lg: Vec<(usize, i128, i128, i128)> = g
                    .layer_indices
                    .iter()
                    .map(|&r| (r, g_q[r] / g.k, g_q[r] % g.k, g.k))
                    .collect();
                lg.sort_unstable_by_key(|t| t.2);
                let pinned_q_min: i128 = lg
                    .iter()
                    .filter(|t| pinned[t.0])
                    .map(|t| t.1)
                    .sum();
                let upgradable_cnt = lg.iter().filter(|t| t.1 > 0 && !pinned[t.0]).count() as i128;
                steps.push(ChainStepInfo {
                    own_mask,
                    q_max: g.q_max,
                    pinned_q_min,
                    p_lo: lo,
                    p_hi: hi,
                    upgradable_cnt,
                    layer_g: lg,
                });
            }
            if c_col > suf_gross + fixed_cap_sum {
                return Some(false);
            }
            // Forward + backward monotone bound propagation along the chain before DFS.
            for pos in 0..steps.len() {
                if pos == 0 {
                    steps[pos].p_lo = steps[pos].p_lo.max(steps[pos].pinned_q_min);
                    steps[pos].p_hi = steps[pos].p_hi.min(steps[pos].q_max);
                } else {
                    let prev_lo = steps[pos - 1].p_lo;
                    let prev_hi = steps[pos - 1].p_hi;
                    steps[pos].p_lo = steps[pos].p_lo.max(prev_lo + steps[pos].pinned_q_min);
                    steps[pos].p_hi = steps[pos].p_hi.min(prev_hi.saturating_add(steps[pos].q_max));
                }
                if steps[pos].p_lo > steps[pos].p_hi {
                    return Some(false);
                }
            }
            for pos in (0..steps.len().saturating_sub(1)).rev() {
                let next_lo = steps[pos + 1].p_lo;
                let next_hi = steps[pos + 1].p_hi;
                let next_q = steps[pos + 1].q_max;
                let next_min = steps[pos + 1].pinned_q_min;
                steps[pos].p_lo = steps[pos].p_lo.max(next_lo.saturating_sub(next_q));
                steps[pos].p_hi = steps[pos].p_hi.min(next_hi.saturating_sub(next_min));
                if steps[pos].p_lo > steps[pos].p_hi {
                    return Some(false);
                }
            }
            chain_infos.push(steps);
        }

        let mut flat_nodes: Vec<(usize, usize)> = Vec::new();
        for (ci, steps) in chain_infos.iter().enumerate() {
            for pos in 0..steps.len() {
                flat_nodes.push((ci, pos));
            }
        }

        let mut prev_p = vec![0i128; chains.len()];
        let mut d_cur = *c_rem;
        let mut chosen_caps: Vec<(usize, u32, i32)> = Vec::with_capacity(n_layers);

        fn dfs_nodes(
            idx: usize,
            flat_nodes: &[(usize, usize)],
            chain_infos: &[Vec<ChainStepInfo>],
            supers: &[FreeSuper],
            chains: &[Vec<usize>],
            pinned: &[bool; MAX_EXACT_LAYERS],
            fixed_cap_sum: i128,
            prev_p: &mut [i128],
            d_cur: &mut [i128; 32],
            chosen_caps: &mut Vec<(usize, u32, i32)>,
            w_seats: &[usize],
            fixed_nodes: &[FixedExpNode],
            check_flow_for: &dyn Fn(&[i128; 32], &[(usize, u32, i32)], &[FixedExpNode]) -> bool,
            budget: &mut usize,
        ) -> Option<bool> {
            if *budget == 0 {
                return None;
            }
            *budget -= 1;

            if idx == flat_nodes.len() {
                return Some(check_flow_for(d_cur, chosen_caps, fixed_nodes));
            }

            let (ci, pos) = flat_nodes[idx];
            let step = &chain_infos[ci][pos];
            let g = &supers[chains[ci][pos]];
            let p_before = if pos == 0 { 0 } else { prev_p[ci] };
            let min_p = step.p_lo.max(p_before + step.pinned_q_min);
            let max_p = step.p_hi.min(p_before + step.q_max);
            if min_p > max_p {
                return Some(false);
            }

            // Dominance-reduced candidate list on monotone block-push chains:
            // push `max_p`, all upgradable-threshold values `p_before + q_max - u` (1..=upgradable_cnt),
            // and `min_step_p = p_before + pinned_q_min`, sorted descending without duplicates.
            let mut cands_p = [0i128; MAX_EXACT_LAYERS + 3];
            let mut cand_len = 0usize;
            let mut push_cand = |val: i128| {
                if val >= min_p && val <= max_p && !cands_p[..cand_len].contains(&val) {
                    cands_p[cand_len] = val;
                    cand_len += 1;
                }
            };
            push_cand(max_p);
            for u in 1..=step.upgradable_cnt {
                push_cand(p_before + step.q_max - u);
            }
            if pos > 0 || step.pinned_q_min > 0 {
                push_cand(p_before + step.pinned_q_min);
            }
            cands_p[..cand_len].sort_unstable_by(|a, b| b.cmp(a));

            for &p_val in &cands_p[..cand_len] {
                let q_val = p_val - p_before;
                let s_q = step.q_max - q_val;
                let mut upgrades_left = s_q.min(step.upgradable_cnt);
                let old_len = chosen_caps.len();
                for &(r, gq, gr, k) in &step.layer_g {
                    let cap_r = if gq > 0 && !pinned[r] && upgrades_left > 0 {
                        upgrades_left -= 1;
                        (k - 1) as i32
                    } else {
                        gr as i32
                    };
                    chosen_caps.push((r, g.winners, cap_r));
                }

                let mut om = step.own_mask;
                let mut d_chain_ok = true;
                while om != 0 {
                    let s = om.trailing_zeros() as usize;
                    om &= om - 1;
                    d_cur[s] -= p_val;
                    if d_cur[s] < 0 {
                        d_chain_ok = false;
                    }
                }

                if d_chain_ok {
                    let next_prev = prev_p[ci];
                    prev_p[ci] = p_val;

                    let mut total_d_prefix = 0i128;
                    let mut total_cap_prefix: i128 = fixed_cap_sum;
                    for &(_, _, c) in chosen_caps.iter() {
                        total_cap_prefix += c as i128;
                    }
                    for &s in w_seats {
                        let mut finalized = true;
                        for &(cj, pj) in &flat_nodes[(idx + 1)..] {
                            if (chain_infos[cj][pj].own_mask & (1u32 << s)) != 0 {
                                finalized = false;
                                break;
                            }
                        }
                        if finalized {
                            total_d_prefix += d_cur[s];
                        }
                    }

                    let res = if total_d_prefix <= total_cap_prefix {
                        dfs_nodes(
                            idx + 1,
                            flat_nodes,
                            chain_infos,
                            supers,
                            chains,
                            pinned,
                            fixed_cap_sum,
                            prev_p,
                            d_cur,
                            chosen_caps,
                            w_seats,
                            fixed_nodes,
                            check_flow_for,
                            budget,
                        )
                    } else {
                        Some(false)
                    };
                    prev_p[ci] = next_prev;
                    if res != Some(false) {
                        let mut om_r = step.own_mask;
                        while om_r != 0 {
                            let s = om_r.trailing_zeros() as usize;
                            om_r &= om_r - 1;
                            d_cur[s] += p_val;
                        }
                        chosen_caps.truncate(old_len);
                        return res;
                    }
                }

                let mut om_r = step.own_mask;
                while om_r != 0 {
                    let s = om_r.trailing_zeros() as usize;
                    om_r &= om_r - 1;
                    d_cur[s] += p_val;
                }
                chosen_caps.truncate(old_len);
            }
            Some(false)
        }

        dfs_nodes(
            0,
            &flat_nodes,
            &chain_infos,
            &supers,
            &chains,
            &pinned,
            fixed_cap_sum,
            &mut prev_p,
            &mut d_cur,
            &mut chosen_caps,
            w_seats,
            fixed_nodes,
            &check_flow_for,
            budget,
        )
    };

    fn search_exp_assign(
        ei: usize,
        exp_layers: &[usize],
        q_cands_per_exp: &[Vec<i128>],
        g_q: &[i128; MAX_EXACT_LAYERS],
        subsets: &[u32; MAX_EXACT_LAYERS],
        exp_mask: &[u32; MAX_EXACT_LAYERS],
        ex_q: &[[i128; MAX_EXACT_LAYERS]; 32],
        c_rem: &mut [i128; 32],
        exp_untagged_cnt: &mut [i128; 32],
        fixed_nodes: &mut Vec<FixedExpNode>,
        solve_for_c_rem: &dyn Fn(
            &[i128; 32],
            &[i128; 32],
            &[FixedExpNode],
            &mut usize,
        ) -> Option<bool>,
        budget: &mut usize,
    ) -> Option<bool> {
        if ei == exp_layers.len() {
            return solve_for_c_rem(c_rem, exp_untagged_cnt, fixed_nodes, budget);
        }
        let r = exp_layers[ei];
        let kr = subsets[r].count_ones() as i128;
        let gq = g_q[r] / kr;
        let untagged = subsets[r] & !exp_mask[r];

        for &q_val in &q_cands_per_exp[ei] {
            let mut exp_odd = 0i128;
            let mut wm = exp_mask[r];
            while wm != 0 {
                let s = wm.trailing_zeros() as usize;
                wm &= wm - 1;
                exp_odd += ex_q[s][r] - q_val;
            }
            let layer_cap = if q_val < gq { kr - 1 } else { g_q[r] % kr };
            let free_cap = layer_cap - exp_odd;

            let mut applied_exp = 0u32;
            let mut applied_unt = 0u32;
            let mut ok = true;

            let mut em = exp_mask[r];
            while em != 0 {
                let s = em.trailing_zeros() as usize;
                em &= em - 1;
                c_rem[s] -= ex_q[s][r];
                applied_exp |= 1u32 << s;
                if c_rem[s] < 0 {
                    ok = false;
                }
            }
            let mut um = untagged;
            while um != 0 {
                let s = um.trailing_zeros() as usize;
                um &= um - 1;
                c_rem[s] -= q_val;
                applied_unt |= 1u32 << s;
                if free_cap > 0 {
                    exp_untagged_cnt[s] += 1;
                }
                if c_rem[s] < 0 {
                    ok = false;
                }
            }
            let pushed_node = untagged != 0 && free_cap > 0;
            if pushed_node {
                fixed_nodes.push(FixedExpNode {
                    untagged_mask: untagged,
                    free_cap: free_cap as i32,
                });
            }

            let res = if ok {
                search_exp_assign(
                    ei + 1,
                    exp_layers,
                    q_cands_per_exp,
                    g_q,
                    subsets,
                    exp_mask,
                    ex_q,
                    c_rem,
                    exp_untagged_cnt,
                    fixed_nodes,
                    solve_for_c_rem,
                    budget,
                )
            } else {
                Some(false)
            };

            if pushed_node {
                fixed_nodes.pop();
            }
            let mut um_r = applied_unt;
            while um_r != 0 {
                let s = um_r.trailing_zeros() as usize;
                um_r &= um_r - 1;
                c_rem[s] += q_val;
                if free_cap > 0 {
                    exp_untagged_cnt[s] -= 1;
                }
            }
            let mut em_r = applied_exp;
            while em_r != 0 {
                let s = em_r.trailing_zeros() as usize;
                em_r &= em_r - 1;
                c_rem[s] += ex_q[s][r];
            }

            if res != Some(false) {
                return res;
            }
        }
        Some(false)
    }

    let mut c_rem = seat_c;
    let mut exp_untagged_cnt = [0i128; 32];
    let mut fixed_nodes = Vec::with_capacity(exp_layers.len());
    let mut budget = 500_000usize;
    match search_exp_assign(
        0,
        &exp_layers,
        &q_cands_per_exp,
        &g_q,
        subsets,
        &exp_mask,
        &ex_q,
        &mut c_rem,
        &mut exp_untagged_cnt,
        &mut fixed_nodes,
        &solve_for_c_rem,
        &mut budget,
    ) {
        Some(res) => DiscreteExactResult::Resolved(res),
        None => DiscreteExactResult::Resolved(false),
    }
}

/// Exact joint validation over all pot layers and winners: ensures explicit layer caps cannot overlap
/// with untagged payouts, enforces optional single-board NLH 7-card showdown ties whenever two winners
/// split a layer with revealed hole cards, and checks strict per-winner + global chip conservation.
/// Returns `Ok(has_same_pot_split)` if feasible, or `Err(excess_units)` if impossible.
#[allow(clippy::too_many_arguments)]
pub fn check_joint_payout_feasibility(
    layers: &[ExactPotLayer],
    collected: &[Units],
    explicit_seat_layer: &[(usize, usize, Units)],
    fees: Units,
    splash_dropped: Units,
    chip_tolerance: Units,
    declared: Option<DeclaredPotBreakdown<'_>>,
    nlh_showdown_ranks: Option<&[Option<u32>]>,
) -> Result<bool, Units> {
    check_joint_payout_feasibility_with_currency(
        layers,
        collected,
        explicit_seat_layer,
        fees,
        splash_dropped,
        chip_tolerance,
        chip_tolerance >= crate::UNIT_SCALE,
        declared,
        nlh_showdown_ranks,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn check_joint_payout_feasibility_with_currency(
    layers: &[ExactPotLayer],
    collected: &[Units],
    explicit_seat_layer: &[(usize, usize, Units)],
    fees: Units,
    splash_dropped: Units,
    chip_tolerance: Units,
    is_chip_currency: bool,
    declared: Option<DeclaredPotBreakdown<'_>>,
    nlh_showdown_ranks: Option<&[Option<u32>]>,
) -> Result<bool, Units> {
    check_joint_payout_feasibility_with_showdown(
        layers,
        collected,
        explicit_seat_layer,
        fees,
        splash_dropped,
        chip_tolerance,
        is_chip_currency,
        declared,
        nlh_showdown_ranks,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn check_joint_payout_feasibility_with_showdown(
    layers: &[ExactPotLayer],
    collected: &[Units],
    explicit_seat_layer: &[(usize, usize, Units)],
    fees: Units,
    splash_dropped: Units,
    chip_tolerance: Units,
    is_chip_currency: bool,
    declared: Option<DeclaredPotBreakdown<'_>>,
    nlh_showdown_ranks: Option<&[Option<u32>]>,
    showdown_ctx: Option<&NlhShowdownContext>,
) -> Result<bool, Units> {
    check_joint_payout_feasibility_and_resolve_net(
        layers,
        collected,
        explicit_seat_layer,
        fees,
        splash_dropped,
        chip_tolerance,
        is_chip_currency,
        declared,
        nlh_showdown_ranks,
        showdown_ctx,
    )
    .map(|(split, _)| split)
}

fn resolve_feasible_partial_net_layers(
    n_layers: usize,
    eff_g: &[i128],
    fees_nn: i128,
    splash_bonus: i128,
    splash_dropped: Units,
    pnet: &[Option<i128>],
    chosen_arr: &[u32; MAX_EXACT_LAYERS],
    w_seats: &[usize],
    collected: &[Units],
    explicit: &[[Units; MAX_EXACT_LAYERS]],
    chip_tolerance: Units,
    is_chip_currency: bool,
) -> Option<Vec<Units>> {
    if n_layers == 0 || n_layers > MAX_EXACT_LAYERS {
        return None;
    }
    let total_gross: i128 = eff_g[..n_layers].iter().sum();
    let total_net: i128 = (total_gross - fees_nn.max(0)).max(0);
    let mut lo = [0i128; MAX_EXACT_LAYERS];
    let mut hi = [0i128; MAX_EXACT_LAYERS];
    let mut pref: [Option<i128>; MAX_EXACT_LAYERS] = [None; MAX_EXACT_LAYERS];
    for r in 0..n_layers {
        if let Some(v) = pnet[r] {
            if v < 0 || v > eff_g[r] {
                return None;
            }
            lo[r] = v;
            hi[r] = v;
            pref[r] = Some(v);
        } else {
            lo[r] = 0;
            hi[r] = eff_g[r].max(0);
        }
    }

    let q = infer_odd_chip_quantum(
        &eff_g[..n_layers],
        w_seats,
        collected,
        explicit,
        fees_nn,
        n_layers,
        chip_tolerance,
        is_chip_currency,
    );
    if splash_bonus == 0 {
        for &s in w_seats {
            for r in 0..n_layers {
                let ex = explicit[s][r] as i128;
                if ex > 0 {
                    let k = chosen_arr[r].count_ones() as i128;
                    if k == 1 {
                        lo[r] = lo[r].max(ex);
                    } else if k >= 2 {
                        let b_lo = k.saturating_mul(ex).saturating_sub((k - 1) * q);
                        let b_hi = k.saturating_mul(ex).saturating_add((k - 1) * q);
                        lo[r] = lo[r].max(b_lo);
                        hi[r] = hi[r].min(b_hi);
                        if pref[r].is_none() {
                            pref[r] = Some(k.saturating_mul(ex));
                        }
                    }
                }
            }
        }
        for _ in 0..16 {
            let lo_sum: i128 = lo[..n_layers].iter().sum();
            let hi_sum: i128 = hi[..n_layers].iter().sum();
            for r in 0..n_layers {
                let other_hi = hi_sum - hi[r];
                let other_lo = lo_sum - lo[r];
                lo[r] = lo[r].max(total_net - other_hi);
                hi[r] = hi[r].min(total_net - other_lo);
                if lo[r] > hi[r] {
                    return None;
                }
            }
            for &s in w_seats {
                let mut won_layers: Vec<(usize, i128)> = Vec::new();
                for r in 0..n_layers {
                    if (chosen_arr[r] & (1u32 << s)) != 0 {
                        won_layers.push((r, chosen_arr[r].count_ones() as i128));
                    }
                }
                if won_layers.len() == 1 {
                    let (r0, k) = won_layers[0];
                    let c = collected[s] as i128;
                    if k == 1 {
                        lo[r0] = lo[r0].max(c);
                        hi[r0] = hi[r0].min(c);
                    } else if k >= 2 {
                        let b_lo = k.saturating_mul(c).saturating_sub((k - 1) * q);
                        let b_hi = k.saturating_mul(c).saturating_add((k - 1) * q);
                        lo[r0] = lo[r0].max(b_lo);
                        hi[r0] = hi[r0].min(b_hi);
                        if pref[r0].is_none() {
                            pref[r0] = Some(k.saturating_mul(c));
                        }
                    }
                    if lo[r0] > hi[r0] {
                        return None;
                    }
                } else if !won_layers.is_empty() {
                    let c = collected[s] as i128;
                    let mut total_min_s = 0i128;
                    let mut total_max_s = 0i128;
                    let mut s_mins = [0i128; MAX_EXACT_LAYERS];
                    let mut s_maxs = [0i128; MAX_EXACT_LAYERS];
                    for &(r, kr) in &won_layers {
                        let mn = if kr == 1 {
                            lo[r]
                        } else {
                            ((lo[r] / kr) - q).max(0)
                        };
                        let mx = if kr == 1 {
                            hi[r]
                        } else {
                            ((hi[r] + kr - 1) / kr) + q
                        };
                        s_mins[r] = mn;
                        s_maxs[r] = mx;
                        total_min_s += mn;
                        total_max_s += mx;
                    }
                    for &(r, kr) in &won_layers {
                        let other_min = total_min_s - s_mins[r];
                        let other_max = total_max_s - s_maxs[r];
                        let s_lo = c - other_max;
                        let s_hi = c - other_min;
                        if kr == 1 {
                            lo[r] = lo[r].max(s_lo);
                            hi[r] = hi[r].min(s_hi);
                        } else {
                            lo[r] = lo[r].max(kr.saturating_mul((s_lo - q).max(0)));
                            hi[r] = hi[r].min(
                                kr.saturating_mul(s_hi.max(0))
                                    .saturating_add((kr - 1) * q + (kr - 1)),
                            );
                        }
                        if lo[r] > hi[r] {
                            return None;
                        }
                    }
                }
            }
        }
    }

    let validate_vec = |cand: &[i128]| -> bool {
        splash_bonus > 0
            || verify_fixed_net_assignment(
                n_layers,
                &cand[..n_layers],
                &chosen_arr[..n_layers],
                w_seats,
                collected,
                explicit,
                0,
                splash_dropped,
                chip_tolerance,
                is_chip_currency,
            )
    };

    // Group layers sharing identical winner bitmasks `chosen_arr[r]` and solve aggregate
    // group targets `S_g` against seat collection equations and total net.
    let mut groups: Vec<(u32, Vec<usize>)> = Vec::with_capacity(n_layers);
    for r in 0..n_layers {
        let w = chosen_arr[r];
        if let Some((_, idxs)) = groups.iter_mut().find(|(gw, _)| *gw == w) {
            idxs.push(r);
        } else {
            groups.push((w, vec![r]));
        }
    }
    let m_groups = groups.len();
    let mut g_lo = vec![0i128; m_groups];
    let mut g_hi = vec![0i128; m_groups];
    for (gi, (_, idxs)) in groups.iter().enumerate() {
        g_lo[gi] = idxs.iter().map(|&r| lo[r]).sum();
        g_hi[gi] = idxs.iter().map(|&r| hi[r]).sum();
    }
    if splash_bonus == 0 && m_groups > 0 {
        for _ in 0..16 {
            let g_lo_sum: i128 = g_lo.iter().sum();
            let g_hi_sum: i128 = g_hi.iter().sum();
            for gi in 0..m_groups {
                let other_hi = g_hi_sum - g_hi[gi];
                let other_lo = g_lo_sum - g_lo[gi];
                g_lo[gi] = g_lo[gi].max(total_net - other_hi);
                g_hi[gi] = g_hi[gi].min(total_net - other_lo);
                if g_lo[gi] > g_hi[gi] {
                    return None;
                }
            }
            for &s in w_seats {
                let bit = 1u32 << s;
                let c = collected[s] as i128;
                let mut total_min_s = 0i128;
                let mut total_max_s = 0i128;
                let mut s_mins = vec![0i128; m_groups];
                let mut s_maxs = vec![0i128; m_groups];
                for (gi, &(w, ref idxs)) in groups.iter().enumerate() {
                    if (w & bit) == 0 {
                        continue;
                    }
                    let kg = w.count_ones() as i128;
                    let cnt_g = idxs.len() as i128;
                    let mn = if kg == 1 {
                        g_lo[gi]
                    } else {
                        ((g_lo[gi] / kg) - cnt_g * q).max(0)
                    };
                    let mx = if kg == 1 {
                        g_hi[gi]
                    } else {
                        ((g_hi[gi] + kg - 1) / kg) + cnt_g * q
                    };
                    s_mins[gi] = mn;
                    s_maxs[gi] = mx;
                    total_min_s += mn;
                    total_max_s += mx;
                }
                for (gi, &(w, ref idxs)) in groups.iter().enumerate() {
                    if (w & bit) == 0 {
                        continue;
                    }
                    let kg = w.count_ones() as i128;
                    let cnt_g = idxs.len() as i128;
                    let other_min = total_min_s - s_mins[gi];
                    let other_max = total_max_s - s_maxs[gi];
                    let s_lo = c - other_max;
                    let s_hi = c - other_min;
                    if kg == 1 {
                        g_lo[gi] = g_lo[gi].max(s_lo);
                        g_hi[gi] = g_hi[gi].min(s_hi);
                    } else {
                        g_lo[gi] = g_lo[gi].max(kg.saturating_mul((s_lo - cnt_g * q).max(0)));
                        g_hi[gi] = g_hi[gi].min(
                            kg.saturating_mul(s_hi.max(0))
                                .saturating_add((kg - 1) * cnt_g * q + (kg - 1)),
                        );
                    }
                    if g_lo[gi] > g_hi[gi] {
                        return None;
                    }
                }
            }
        }
    }

    let distribute_group_targets = |g_targets: &[i128]| -> Option<Vec<Units>> {
        if g_targets.len() != m_groups {
            return None;
        }
        let mut cand = vec![0i128; n_layers];
        for (gi, (_, idxs)) in groups.iter().enumerate() {
            let mut sum_lo_g = 0i128;
            let mut sum_cap_g = 0i128;
            for &r in idxs {
                cand[r] = lo[r];
                sum_lo_g += lo[r];
                sum_cap_g += (hi[r] - lo[r]).max(0);
            }
            let rem = g_targets[gi] - sum_lo_g;
            if rem < 0 || rem > sum_cap_g {
                return None;
            }
            if rem > 0 {
                if q > 1 {
                    let cap_q_sum: i128 = idxs.iter().map(|&r| (hi[r] - cand[r]).max(0) / q).sum();
                    let rem_q = (rem / q).min(cap_q_sum);
                    if rem_q > 0 && cap_q_sum > 0 {
                        let mut q_rems: Vec<(usize, i128, i128, i128)> =
                            Vec::with_capacity(idxs.len());
                        let mut q_assigned = 0i128;
                        for (pos, &r) in idxs.iter().enumerate() {
                            let cap_qr = (hi[r] - cand[r]).max(0) / q;
                            let num = rem_q.saturating_mul(cap_qr);
                            let add_q = num / cap_q_sum;
                            let md = num % cap_q_sum;
                            cand[r] += add_q * q;
                            q_assigned += add_q;
                            q_rems.push((
                                r,
                                add_q,
                                cap_qr,
                                md * (idxs.len() as i128) - (pos as i128),
                            ));
                        }
                        let mut left_q = rem_q - q_assigned;
                        q_rems.sort_by(|a, b| b.3.cmp(&a.3));
                        for (r, add_q, cap_qr, _) in q_rems {
                            if left_q <= 0 {
                                break;
                            }
                            if add_q < cap_qr {
                                cand[r] += q;
                                left_q -= 1;
                            }
                        }
                    }
                }
                let rem_after_q = g_targets[gi] - idxs.iter().map(|&r| cand[r]).sum::<i128>();
                let sum_cap_rem: i128 = idxs.iter().map(|&r| (hi[r] - cand[r]).max(0)).sum();
                if rem_after_q < 0 || rem_after_q > sum_cap_rem {
                    return None;
                }
                if rem_after_q > 0 {
                    let mut rems: Vec<(usize, i128, i128, i128)> = Vec::with_capacity(idxs.len());
                    let mut assigned = 0i128;
                    for (pos, &r) in idxs.iter().enumerate() {
                        let cap_r = (hi[r] - cand[r]).max(0);
                        let num = rem_after_q.saturating_mul(cap_r);
                        let add = num / sum_cap_rem;
                        let md = num % sum_cap_rem;
                        cand[r] += add;
                        assigned += add;
                        rems.push((r, add, cap_r, md * (idxs.len() as i128) - (pos as i128)));
                    }
                    let mut left = rem_after_q - assigned;
                    rems.sort_by(|a, b| b.3.cmp(&a.3));
                    for (r, add, cap_r, _) in rems {
                        if left <= 0 {
                            break;
                        }
                        if add < cap_r {
                            cand[r] += 1;
                            left -= 1;
                        }
                    }
                }
            }
        }
        if cand.iter().any(|&v| v < 0 || v > i64::MAX as i128) {
            return None;
        }
        if validate_vec(&cand) {
            return Some(cand.into_iter().map(|v| v as Units).collect());
        }

        // Exact odd-chip parity / remainder search over unpinned tied layers in each tied group.
        if splash_bonus == 0 && q > 0 {
            let div_ceil = |a: i128, b: i128| -> i128 {
                if a >= 0 {
                    (a + b - 1) / b
                } else {
                    a / b
                }
            };
            let div_floor = |a: i128, b: i128| -> i128 {
                if a >= 0 {
                    a / b
                } else {
                    (a - b + 1) / b
                }
            };

            let tied_gis: Vec<usize> = (0..m_groups)
                .filter(|&gi| {
                    let (w, ref idxs) = groups[gi];
                    w.count_ones() >= 2
                        && idxs
                            .iter()
                            .filter(|&&r| pnet[r].is_none() && lo[r] < hi[r])
                            .count()
                            >= 2
                })
                .collect();

            #[allow(clippy::too_many_arguments)]
            fn try_solve_groups_odd_parity(
                t_pos: usize,
                tied_gis: &[usize],
                groups: &[(u32, Vec<usize>)],
                pnet: &[Option<i128>],
                lo: &[i128],
                hi: &[i128],
                q: i128,
                cand: &mut [i128],
                validate_vec: &dyn Fn(&[i128]) -> bool,
                div_ceil: &dyn Fn(i128, i128) -> i128,
                div_floor: &dyn Fn(i128, i128) -> i128,
            ) -> Option<Vec<Units>> {
                if t_pos == tied_gis.len() {
                    return if cand.iter().all(|&v| v >= 0 && v <= i64::MAX as i128)
                        && validate_vec(cand)
                    {
                        Some(cand.iter().map(|&v| v as Units).collect())
                    } else {
                        None
                    };
                }
                let gi = tied_gis[t_pos];
                let (w, ref idxs) = groups[gi];
                let k = w.count_ones() as i128;
                let u_idxs: Vec<usize> = idxs
                    .iter()
                    .copied()
                    .filter(|&r| pnet[r].is_none() && lo[r] < hi[r])
                    .collect();
                let fine: Vec<i128> = u_idxs.iter().map(|&r| cand[r] % q).collect();
                let t_u: i128 = u_idxs.iter().map(|&r| cand[r]).sum();
                let fine_sum: i128 = fine.iter().sum();
                if (t_u - fine_sum) % q != 0 {
                    return None;
                }
                let t_q = (t_u - fine_sum) / q;
                let lo_q: Vec<i128> = u_idxs
                    .iter()
                    .enumerate()
                    .map(|(i, &r)| div_ceil(lo[r] - fine[i], q))
                    .collect();
                let hi_q: Vec<i128> = u_idxs
                    .iter()
                    .enumerate()
                    .map(|(i, &r)| div_floor(hi[r] - fine[i], q))
                    .collect();
                if (0..u_idxs.len()).any(|i| lo_q[i] > hi_q[i] || lo_q[i] < 0) {
                    return None;
                }

                let m_u = u_idxs.len();
                let max_rem_sum = (m_u as i128) * (k - 1);
                let rem_mod = ((t_q % k) + k) % k;
                let mut r_sum = rem_mod;
                while r_sum <= max_rem_sum && r_sum <= t_q {
                    let b_sum = (t_q - r_sum) / k;
                    let mut suf_max_rem = vec![0i128; m_u + 1];
                    for i in (0..m_u).rev() {
                        suf_max_rem[i] =
                            suf_max_rem[i + 1] + (k - 1).min(hi_q[i] - lo_q[i] + k - 1);
                    }
                    let mut chosen_rem = vec![0i128; m_u];
                    let mut chosen_blo = vec![0i128; m_u];
                    let mut chosen_bhi = vec![0i128; m_u];
                    let mut attempts = 0usize;

                    #[allow(clippy::too_many_arguments)]
                    fn dfs_rem_multi(
                        i: usize,
                        rem_left: i128,
                        b_lo_acc: i128,
                        b_hi_acc: i128,
                        b_sum: i128,
                        k: i128,
                        q: i128,
                        m_u: usize,
                        u_idxs: &[usize],
                        fine: &[i128],
                        lo_q: &[i128],
                        hi_q: &[i128],
                        suf_max_rem: &[i128],
                        chosen_rem: &mut [i128],
                        chosen_blo: &mut [i128],
                        chosen_bhi: &mut [i128],
                        cand: &mut [i128],
                        attempts: &mut usize,
                        t_pos: usize,
                        tied_gis: &[usize],
                        groups: &[(u32, Vec<usize>)],
                        pnet: &[Option<i128>],
                        lo: &[i128],
                        hi: &[i128],
                        validate_vec: &dyn Fn(&[i128]) -> bool,
                        div_ceil: &dyn Fn(i128, i128) -> i128,
                        div_floor: &dyn Fn(i128, i128) -> i128,
                    ) -> Option<Vec<Units>> {
                        if rem_left < 0 || rem_left > suf_max_rem[i] || *attempts >= 64 {
                            return None;
                        }
                        if i == m_u {
                            if rem_left != 0 || b_sum < b_lo_acc || b_sum > b_hi_acc {
                                return None;
                            }
                            *attempts += 1;
                            let mut b_vec = chosen_blo.to_vec();
                            let rem_b_init = b_sum - b_lo_acc;
                            let cap_b_sum: i128 = (0..m_u)
                                .map(|j| (chosen_bhi[j] - b_vec[j]).max(0))
                                .sum();
                            if rem_b_init > 0 && cap_b_sum > 0 {
                                let mut b_rems: Vec<(usize, i128, i128, i128)> =
                                    Vec::with_capacity(m_u);
                                let mut assigned_b = 0i128;
                                for j in 0..m_u {
                                    let cap_j = (chosen_bhi[j] - b_vec[j]).max(0);
                                    let num = rem_b_init.saturating_mul(cap_j);
                                    let add = num / cap_b_sum;
                                    let md = num % cap_b_sum;
                                    b_vec[j] += add;
                                    assigned_b += add;
                                    b_rems.push((j, add, cap_j, md * (m_u as i128) - (j as i128)));
                                }
                                let mut left_b = rem_b_init - assigned_b;
                                b_rems.sort_by(|a, b| b.3.cmp(&a.3));
                                for (j, add, cap_j, _) in b_rems {
                                    if left_b <= 0 {
                                        break;
                                    }
                                    if add < cap_j {
                                        b_vec[j] += 1;
                                        left_b -= 1;
                                    }
                                }
                            }
                            let rem_b = b_sum - b_vec.iter().sum::<i128>();
                            if rem_b != 0 {
                                return None;
                            }
                            let saved: Vec<i128> = u_idxs.iter().map(|&r| cand[r]).collect();
                            for j in 0..m_u {
                                cand[u_idxs[j]] = (k * b_vec[j] + chosen_rem[j]) * q + fine[j];
                            }
                            if let Some(found) = try_solve_groups_odd_parity(
                                t_pos + 1,
                                tied_gis,
                                groups,
                                pnet,
                                lo,
                                hi,
                                q,
                                cand,
                                validate_vec,
                                div_ceil,
                                div_floor,
                            ) {
                                return Some(found);
                            }
                            for j in 0..m_u {
                                cand[u_idxs[j]] = saved[j];
                            }
                            return None;
                        }
                        for rem in (0..k).rev() {
                            if rem > rem_left {
                                continue;
                            }
                            let b_lo = div_ceil(lo_q[i] - rem, k).max(0);
                            let b_hi = div_floor(hi_q[i] - rem, k);
                            if b_lo <= b_hi {
                                chosen_rem[i] = rem;
                                chosen_blo[i] = b_lo;
                                chosen_bhi[i] = b_hi;
                                if let Some(found) = dfs_rem_multi(
                                    i + 1,
                                    rem_left - rem,
                                    b_lo_acc + b_lo,
                                    b_hi_acc + b_hi,
                                    b_sum,
                                    k,
                                    q,
                                    m_u,
                                    u_idxs,
                                    fine,
                                    lo_q,
                                    hi_q,
                                    suf_max_rem,
                                    chosen_rem,
                                    chosen_blo,
                                    chosen_bhi,
                                    cand,
                                    attempts,
                                    t_pos,
                                    tied_gis,
                                    groups,
                                    pnet,
                                    lo,
                                    hi,
                                    validate_vec,
                                    div_ceil,
                                    div_floor,
                                ) {
                                    return Some(found);
                                }
                            }
                        }
                        None
                    }

                    if let Some(found) = dfs_rem_multi(
                        0,
                        r_sum,
                        0,
                        0,
                        b_sum,
                        k,
                        q,
                        m_u,
                        &u_idxs,
                        &fine,
                        &lo_q,
                        &hi_q,
                        &suf_max_rem,
                        &mut chosen_rem,
                        &mut chosen_blo,
                        &mut chosen_bhi,
                        cand,
                        &mut attempts,
                        t_pos,
                        tied_gis,
                        groups,
                        pnet,
                        lo,
                        hi,
                        validate_vec,
                        div_ceil,
                        div_floor,
                    ) {
                        return Some(found);
                    }
                    r_sum += k;
                }
                None
            }

            if !tied_gis.is_empty() {
                let mut work_cand = cand.clone();
                if let Some(found) = try_solve_groups_odd_parity(
                    0,
                    &tied_gis,
                    &groups,
                    pnet,
                    &lo,
                    &hi,
                    q,
                    &mut work_cand,
                    &validate_vec,
                    &div_ceil,
                    &div_floor,
                ) {
                    return Some(found);
                }
            }
        }
        None
    };

    if g_lo.iter().zip(g_hi.iter()).all(|(&a, &b)| a == b) {
        if let Some(found) = distribute_group_targets(&g_lo) {
            return Some(found);
        }
    }

    let orig_pinned: Vec<Option<Units>> = (0..n_layers)
        .map(|r| pnet[r].map(|v| v.clamp(0, i64::MAX as i128) as Units))
        .collect();
    if m_groups > 0 && splash_bonus == 0 {
        let mid_init: Vec<f64> = (0..m_groups)
            .map(|gi| 0.5 * (g_lo[gi] + g_hi[gi]) as f64)
            .collect();
        let prop_init: Option<Vec<f64>> = resolve_partial_declared_net_layers_with_floors(
            &eff_g[..n_layers],
            fees_nn,
            splash_bonus,
            &orig_pinned,
            &lo[..n_layers],
        )
        .map(|pv| {
            groups
                .iter()
                .enumerate()
                .map(|(gi, (_, idxs))| {
                    let s: i128 = idxs.iter().map(|&r| pv[r] as i128).sum();
                    s.clamp(g_lo[gi], g_hi[gi]) as f64
                })
                .collect()
        });
        let starts: Vec<Vec<f64>> = prop_init.into_iter().chain(std::iter::once(mid_init)).collect();
        for start in starts {
            let mut x = start;
            for _ in 0..160 {
                for &s in w_seats {
                    let bit = 1u32 << s;
                    let mut pred = 0.0f64;
                    let mut denom = 0.0f64;
                    for (gi, &(w, _)) in groups.iter().enumerate() {
                        if (w & bit) != 0 {
                            let kf = w.count_ones() as f64;
                            pred += x[gi] / kf;
                            denom += 1.0 / (kf * kf);
                        }
                    }
                    if denom > 0.0 {
                        let err = (collected[s] as f64) - pred;
                        let step = err / denom;
                        for (gi, &(w, _)) in groups.iter().enumerate() {
                            if (w & bit) != 0 {
                                let kf = w.count_ones() as f64;
                                x[gi] = (x[gi] + step / kf)
                                    .clamp(g_lo[gi] as f64, g_hi[gi] as f64);
                            }
                        }
                    }
                }
                for _ in 0..8 {
                    let cur: f64 = x.iter().sum();
                    let delta = (total_net as f64) - cur;
                    if delta.abs() <= 1e-6 {
                        break;
                    }
                    let room_sum: f64 = if delta > 0.0 {
                        (0..m_groups)
                            .map(|gi| (g_hi[gi] as f64 - x[gi]).max(0.0))
                            .sum()
                    } else {
                        (0..m_groups)
                            .map(|gi| (x[gi] - g_lo[gi] as f64).max(0.0))
                            .sum()
                    };
                    if room_sum <= 1e-9 {
                        break;
                    }
                    let scale = (delta.abs() / room_sum).min(1.0);
                    for gi in 0..m_groups {
                        if delta > 0.0 {
                            let r = (g_hi[gi] as f64 - x[gi]).max(0.0);
                            x[gi] = (x[gi] + r * scale).min(g_hi[gi] as f64);
                        } else {
                            let r = (x[gi] - g_lo[gi] as f64).max(0.0);
                            x[gi] = (x[gi] - r * scale).max(g_lo[gi] as f64);
                        }
                    }
                }
            }

            let mut s_int: Vec<i128> = (0..m_groups)
                .map(|gi| (x[gi].round() as i128).clamp(g_lo[gi], g_hi[gi]))
                .collect();
            let mut diff = total_net - s_int.iter().sum::<i128>();
            if diff.abs() > (m_groups as i128) * 2 {
                let cap_sum: i128 = if diff > 0 {
                    (0..m_groups).map(|gi| (g_hi[gi] - s_int[gi]).max(0)).sum()
                } else {
                    (0..m_groups).map(|gi| (s_int[gi] - g_lo[gi]).max(0)).sum()
                };
                if cap_sum > 0 {
                    let abs_diff = diff.abs().min(cap_sum);
                    for gi in 0..m_groups {
                        if diff > 0 {
                            let c = (g_hi[gi] - s_int[gi]).max(0);
                            s_int[gi] += (abs_diff.saturating_mul(c)) / cap_sum;
                        } else {
                            let c = (s_int[gi] - g_lo[gi]).max(0);
                            s_int[gi] -= (abs_diff.saturating_mul(c)) / cap_sum;
                        }
                    }
                    diff = total_net - s_int.iter().sum::<i128>();
                }
            }
            while diff != 0 {
                let mut best_gi: Option<(usize, f64)> = None;
                if diff > 0 {
                    for gi in 0..m_groups {
                        if s_int[gi] < g_hi[gi] {
                            let cost = (s_int[gi] + 1) as f64 - x[gi];
                            if best_gi.is_none_or(|(_, bc)| cost < bc) {
                                best_gi = Some((gi, cost));
                            }
                        }
                    }
                    if let Some((gi, _)) = best_gi {
                        s_int[gi] += 1;
                        diff -= 1;
                    } else {
                        break;
                    }
                } else {
                    for gi in 0..m_groups {
                        if s_int[gi] > g_lo[gi] {
                            let cost = x[gi] - (s_int[gi] - 1) as f64;
                            if best_gi.is_none_or(|(_, bc)| cost < bc) {
                                best_gi = Some((gi, cost));
                            }
                        }
                    }
                    if let Some((gi, _)) = best_gi {
                        s_int[gi] -= 1;
                        diff += 1;
                    } else {
                        break;
                    }
                }
            }
            if diff == 0 {
                if let Some(found) = distribute_group_targets(&s_int) {
                    return Some(found);
                }
                if splash_bonus == 0 && m_groups >= 2 && q > 0 {
                    for step_mul in 1..=16i128 {
                        let d = step_mul * q;
                        for a in 0..m_groups {
                            if s_int[a] + d > g_hi[a] {
                                continue;
                            }
                            for b in 0..m_groups {
                                if a == b || s_int[b] - d < g_lo[b] {
                                    continue;
                                }
                                let mut trial = s_int.clone();
                                trial[a] += d;
                                trial[b] -= d;
                                if let Some(found) = distribute_group_targets(&trial) {
                                    return Some(found);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut split_pref_layers: Vec<(usize, Vec<i128>)> = Vec::new();
    let mut fixed_for_alloc: Vec<Option<Units>> = vec![None; n_layers];
    for r in 0..n_layers {
        if let Some(pv) = pnet[r] {
            fixed_for_alloc[r] = Some(pv.clamp(0, i64::MAX as i128) as Units);
        } else if lo[r] == hi[r] {
            fixed_for_alloc[r] = Some(lo[r].clamp(0, i64::MAX as i128) as Units);
        } else if let Some(pr) = pref[r] {
            let center = pr.clamp(lo[r], hi[r]);
            let mut opts = vec![center];
            if splash_bonus == 0 {
                for step in 1..=3i128 {
                    let m = center - step * q;
                    if m >= lo[r] && m <= hi[r] && !opts.contains(&m) {
                        opts.push(m);
                    }
                    let p = center + step * q;
                    if p >= lo[r] && p <= hi[r] && !opts.contains(&p) {
                        opts.push(p);
                    }
                }
                if opts.len() < 4 && (hi[r] - lo[r]) <= 4 {
                    for v in lo[r]..=hi[r] {
                        if !opts.contains(&v) {
                            opts.push(v);
                        }
                    }
                }
            }
            split_pref_layers.push((r, opts));
        }
    }

    let distribute_and_check = |pinned_arr: &[Option<Units>]| -> Option<Vec<Units>> {
        let mut floors = vec![0i128; n_layers];
        for r in 0..n_layers {
            if pinned_arr[r].is_none() {
                floors[r] = lo[r];
            }
        }
        let cand_u = resolve_partial_declared_net_layers_with_floors(
            &eff_g[..n_layers],
            fees_nn,
            splash_bonus,
            pinned_arr,
            &floors,
        )?;
        let cand_i: Vec<i128> = cand_u.iter().map(|&v| v as i128).collect();
        if validate_vec(&cand_i) {
            Some(cand_u)
        } else {
            None
        }
    };

    if split_pref_layers.is_empty() {
        return distribute_and_check(&fixed_for_alloc);
    }

    let mut cur_alloc = fixed_for_alloc;
    fn search_pref(
        idx: usize,
        split_pref_layers: &[(usize, Vec<i128>)],
        cur_alloc: &mut [Option<Units>],
        distribute_and_check: &dyn Fn(&[Option<Units>]) -> Option<Vec<Units>>,
    ) -> Option<Vec<Units>> {
        if idx == split_pref_layers.len() {
            return distribute_and_check(cur_alloc);
        }
        let (r, ref opts) = split_pref_layers[idx];
        for &val in opts {
            cur_alloc[r] = Some(val.clamp(0, i64::MAX as i128) as Units);
            if let Some(found) =
                search_pref(idx + 1, split_pref_layers, cur_alloc, distribute_and_check)
            {
                return Some(found);
            }
        }
        cur_alloc[r] = None;
        None
    }
    if let Some(found) = search_pref(0, &split_pref_layers, &mut cur_alloc, &distribute_and_check) {
        return Some(found);
    }
    distribute_and_check(&orig_pinned)
}

fn layer_winners_beat_losers_with_ranks(
    eligible_mask: u32,
    win_sub: u32,
    fixed_win_rk: Option<u32>,
    ranks: &[Option<u32>],
    showdown_ctx: Option<&NlhShowdownContext>,
) -> bool {
    let mut em = eligible_mask & !win_sub;
    let mut unknown_losers: Vec<usize> = Vec::new();
    let mut known_loser_max: u32 = 0;
    while em != 0 {
        let s = em.trailing_zeros() as usize;
        em &= em - 1;
        if let Some(lrk) = ranks.get(s).copied().flatten() {
            known_loser_max = known_loser_max.max(lrk);
            if let Some(br) = fixed_win_rk {
                if lrk >= br {
                    return false;
                }
            } else if let Some(ctx) = showdown_ctx {
                let mut wm = win_sub;
                while wm != 0 {
                    let ws = wm.trailing_zeros() as usize;
                    wm &= wm - 1;
                    if !can_seat_beat_rank(ctx, ws, lrk) {
                        return false;
                    }
                }
            }
        } else if let Some(ctx) = showdown_ctx {
            unknown_losers.push(s);
            if let Some(br) = fixed_win_rk {
                if !can_seat_lose_to_rank(ctx, s, br) {
                    return false;
                }
            } else if let Some(l_min) = seat_min_rank(ctx, s) {
                known_loser_max = known_loser_max.max(l_min);
                let mut wm = win_sub;
                while wm != 0 {
                    let ws = wm.trailing_zeros() as usize;
                    wm &= wm - 1;
                    if !can_seat_beat_rank(ctx, ws, l_min) {
                        return false;
                    }
                }
            } else {
                return false;
            }
        }
    }
    if fixed_win_rk.is_none() && win_sub.count_ones() >= 2 {
        if let Some(ctx) = showdown_ctx {
            let mut one_card_comps: Vec<Vec<(u8, u32)>> = Vec::new();
            let mut hidden_cnt = 0usize;
            let mut wm = win_sub;
            while wm != 0 {
                let s = wm.trailing_zeros() as usize;
                wm &= wm - 1;
                if ranks.get(s).copied().flatten().is_none() {
                    if let Some(known) = ctx.partial_cards.get(s).copied().flatten() {
                        one_card_comps.push(one_card_completions(known, ctx.board, ctx.dead_mask));
                    } else {
                        hidden_cnt += 1;
                    }
                }
            }
            if !one_card_comps.is_empty() {
                let mut cand_rks: Vec<u32> = one_card_comps[0]
                    .iter()
                    .filter_map(|&(_, rk)| (rk > known_loser_max).then_some(rk))
                    .collect();
                cand_rks.sort_unstable();
                cand_rks.dedup();
                let ok = cand_rks.into_iter().any(|r| {
                    unknown_losers
                        .iter()
                        .all(|&ls| can_seat_lose_to_rank(ctx, ls, r))
                        && can_assign_disjoint_tie_group(
                            r,
                            &one_card_comps,
                            hidden_cnt,
                            ctx.board,
                            ctx.dead_mask,
                        )
                });
                if !ok {
                    return false;
                }
            }
        }
    }
    true
}

    /// Exact general-graph maximum matching on <= 52 physical cards via greedy pass + Edmonds blossom.
    /// Returns `Some(used_vertices_mask)` containing **exactly** `target` vertex-disjoint edges (`2 * target` cards),
    /// or `None` if maximum matching size in the subgraph disjoint from `used_mask` is strictly `< target`.
fn edmonds_find_matching(pairs: &[(u8, u8)], used_mask: u64, target: usize) -> Option<u64> {
    if target == 0 {
        return Some(0);
    }
    let avail_cards = 52usize.saturating_sub(used_mask.count_ones() as usize);
    if avail_cards < target * 2 || pairs.len() < target {
        return None;
    }
    let mut adj = [0u64; 52];
    let mut active_verts = 0u64;
    for &(c1, c2) in pairs {
        if c1 < 52 && c2 < 52 && c1 != c2 {
            let m1 = 1u64 << (c1 as u32);
            let m2 = 1u64 << (c2 as u32);
            if (used_mask & (m1 | m2)) == 0 {
                adj[c1 as usize] |= m2;
                adj[c2 as usize] |= m1;
                active_verts |= m1 | m2;
            }
        }
    }
    if (active_verts.count_ones() as usize) < target * 2 {
        return None;
    }

    let mut match_to = [-1i8; 52];
    let mut matched_mask = 0u64;
    let mut matched_edges = 0usize;

    // Fast greedy pass capped at `target` edges.
    let mut vm = active_verts;
    while vm != 0 && matched_edges < target {
        let u = vm.trailing_zeros() as usize;
        vm &= vm - 1;
        if match_to[u] != -1 {
            continue;
        }
        let cand = adj[u] & !matched_mask;
        if cand != 0 {
            let v = cand.trailing_zeros() as usize;
            match_to[u] = v as i8;
            match_to[v] = u as i8;
            matched_mask |= (1u64 << u) | (1u64 << v);
            matched_edges += 1;
        }
    }
    if matched_edges >= target {
        return Some(matched_mask);
    }

    fn lca(base: &[usize; 52], match_to: &[i8; 52], p: &[i8; 52], mut a: usize, mut b: usize) -> usize {
        let mut used_path = [false; 52];
        loop {
            a = base[a];
            used_path[a] = true;
            if match_to[a] == -1 {
                break;
            }
            a = p[match_to[a] as usize] as usize;
        }
        loop {
            b = base[b];
            if used_path[b] {
                return b;
            }
            b = p[match_to[b] as usize] as usize;
        }
    }

    fn mark_path(
        base: &[usize; 52],
        match_to: &[i8; 52],
        p: &mut [i8; 52],
        blossom: &mut [bool; 52],
        mut v: usize,
        b: usize,
        mut children: usize,
    ) {
        while base[v] != b {
            let mv = match_to[v] as usize;
            blossom[base[v]] = true;
            blossom[base[mv]] = true;
            p[v] = children as i8;
            children = mv;
            v = p[mv] as usize;
        }
    }

    let mut p = [-1i8; 52];
    let mut base = [0usize; 52];
    let mut used = [false; 52];
    let mut blossom = [false; 52];
    let mut q = [0usize; 64];

    let mut roots = active_verts;
    while roots != 0 && matched_edges < target {
        let root = roots.trailing_zeros() as usize;
        roots &= roots - 1;
        if match_to[root] != -1 {
            continue;
        }

        used.fill(false);
        p.fill(-1);
        for (i, b) in base.iter_mut().enumerate() {
            *b = i;
        }
        let mut qh = 0usize;
        let mut qt = 0usize;
        used[root] = true;
        q[qt] = root;
        qt += 1;

        let mut aug_end: Option<usize> = None;
        while qh < qt && aug_end.is_none() {
            let v = q[qh];
            qh += 1;
            let mut nbrs = adj[v];
            while nbrs != 0 {
                let to = nbrs.trailing_zeros() as usize;
                nbrs &= nbrs - 1;
                if base[v] == base[to] || match_to[v] == to as i8 {
                    continue;
                }
                if to == root || (match_to[to] != -1 && p[match_to[to] as usize] != -1) {
                    let curbase = lca(&base, &match_to, &p, v, to);
                    blossom.fill(false);
                    mark_path(&base, &match_to, &mut p, &mut blossom, v, curbase, to);
                    mark_path(&base, &match_to, &mut p, &mut blossom, to, curbase, v);
                    for i in 0..52 {
                        if blossom[base[i]] {
                            base[i] = curbase;
                            if !used[i] {
                                used[i] = true;
                                q[qt] = i;
                                qt += 1;
                            }
                        }
                    }
                } else if p[to] == -1 {
                    p[to] = v as i8;
                    if match_to[to] == -1 {
                        aug_end = Some(to);
                        break;
                    }
                    let nxt = match_to[to] as usize;
                    used[nxt] = true;
                    q[qt] = nxt;
                    qt += 1;
                }
            }
        }

        if let Some(end_v) = aug_end {
            let mut cur = end_v as i8;
            while cur != -1 {
                let pv = p[cur as usize] as usize;
                let ppv = match_to[pv];
                match_to[cur as usize] = pv as i8;
                match_to[pv] = cur;
                cur = ppv;
            }
            matched_edges += 1;
            if matched_edges >= target {
                let mut final_mask = 0u64;
                let mut edge_cnt = 0usize;
                for (u, &mv) in match_to.iter().enumerate() {
                    if mv >= 0 && (u as i8) < mv {
                        final_mask |= (1u64 << u) | (1u64 << (mv as u32));
                        edge_cnt += 1;
                        if edge_cnt == target {
                            break;
                        }
                    }
                }
                return (edge_cnt >= target).then_some(final_mask);
            }
        }
    }
    None
}

fn verify_global_showdown_card_assignment(
    n_layers: usize,
    layers: &[ExactPotLayer],
    chosen: &[u32; MAX_EXACT_LAYERS],
    eff_ranks: Option<&[Option<u32>]>,
    showdown_ctx: Option<&NlhShowdownContext>,
    hidden_cache: &std::sync::OnceLock<Vec<(u32, Vec<(u8, u8)>)>>,
) -> bool {
    let (Some(ranks), Some(ctx)) = (eff_ranks, showdown_ctx) else {
        return true;
    };

    let mut all_elig: u32 = 0;
    for r in 0..n_layers {
        all_elig |= layers[r].eligible_mask;
    }
    if all_elig == 0 {
        return true;
    }

    // Union-Find seats tied in any winning subset `chosen[r]`.
    let mut parent = [0usize; 32];
    for s in 0..32 {
        parent[s] = s;
    }
    fn uf_find(parent: &mut [usize; 32], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    for r in 0..n_layers {
        let w = chosen[r];
        if w.count_ones() >= 2 {
            let first = w.trailing_zeros() as usize;
            let r_first = uf_find(&mut parent, first);
            let mut rem = w & (w - 1);
            while rem != 0 {
                let s = rem.trailing_zeros() as usize;
                rem &= rem - 1;
                let rs = uf_find(&mut parent, s);
                parent[rs] = r_first;
            }
        }
    }

    let mut root_to_cid = [usize::MAX; 32];
    let mut cls_seats: Vec<u32> = Vec::new();
    let mut m_elig = all_elig;
    while m_elig != 0 {
        let s = m_elig.trailing_zeros() as usize;
        m_elig &= m_elig - 1;
        let rt = uf_find(&mut parent, s);
        if root_to_cid[rt] == usize::MAX {
            root_to_cid[rt] = cls_seats.len();
            cls_seats.push(0);
        }
        cls_seats[root_to_cid[rt]] |= 1u32 << s;
    }
    let nc = cls_seats.len();
    let mut seat_cid = [0usize; 32];
    for (ci, &mask) in cls_seats.iter().enumerate() {
        let mut sm = mask;
        while sm != 0 {
            let s = sm.trailing_zeros() as usize;
            sm &= sm - 1;
            seat_cid[s] = ci;
        }
    }

    // Fixed rank & per-seat missing-card requirements per class.
    let mut cls_fixed_rk: Vec<Option<u32>> = vec![None; nc];
    let mut cls_one_card: Vec<Vec<(u8, Vec<(u8, u32)>)>> = vec![Vec::new(); nc];
    let mut cls_hidden_cnt: Vec<usize> = vec![0; nc];
    let mut any_unknown_seats = false;
    let board_rk = eval_5(ctx.board);

    for (ci, &mask) in cls_seats.iter().enumerate() {
        let mut sm = mask;
        while sm != 0 {
            let s = sm.trailing_zeros() as usize;
            sm &= sm - 1;
            let known_opt = ctx.partial_cards.get(s).copied().flatten();
            let rk_opt = ranks.get(s).copied().flatten();
            if let Some(known) = known_opt {
                any_unknown_seats = true;
                let comps = one_card_completions(known, ctx.board, ctx.dead_mask);
                if comps.is_empty() {
                    return false;
                }
                cls_one_card[ci].push((known.0, comps));
            } else if let Some(rk) = rk_opt {
                if let Some(prev) = cls_fixed_rk[ci] {
                    if prev != rk {
                        return false;
                    }
                } else {
                    cls_fixed_rk[ci] = Some(rk);
                }
            } else {
                any_unknown_seats = true;
                cls_hidden_cnt[ci] += 1;
            }
        }
        if let Some(rk) = cls_fixed_rk[ci] {
            for (_, comps) in &cls_one_card[ci] {
                if !comps.iter().any(|&(_, r)| r == rk) {
                    return false;
                }
            }
        }
    }
    if !any_unknown_seats {
        return true;
    }
    if n_layers == 1
        && chosen[0].count_ones() == 1
        && all_elig.count_ones() <= 10
        && cls_fixed_rk.iter().all(Option::is_none)
        && cls_one_card.iter().all(Vec::is_empty)
    {
        return true;
    }

    // Build strict-dominance DAG edges: `class(winner) -> class(loser)`.
    let mut wins_over: Vec<u32> = vec![0; nc];
    let mut indeg: Vec<usize> = vec![0; nc];
    for r in 0..n_layers {
        let win_sub = chosen[r];
        let losers = layers[r].eligible_mask & !win_sub;
        if win_sub == 0 || losers == 0 {
            continue;
        }
        let mut w_cids = 0u32;
        let mut wm = win_sub;
        while wm != 0 {
            let ws = wm.trailing_zeros() as usize;
            wm &= wm - 1;
            w_cids |= 1u32 << seat_cid[ws];
        }
        let mut l_cids = 0u32;
        let mut lm = losers;
        while lm != 0 {
            let ls = lm.trailing_zeros() as usize;
            lm &= lm - 1;
            l_cids |= 1u32 << seat_cid[ls];
        }
        if (w_cids & l_cids) != 0 {
            return false;
        }
        let mut wc = w_cids;
        while wc != 0 {
            let wci = wc.trailing_zeros() as usize;
            wc &= wc - 1;
            let added = l_cids & !wins_over[wci];
            wins_over[wci] |= l_cids;
            let mut ac = added;
            while ac != 0 {
                let lci = ac.trailing_zeros() as usize;
                ac &= ac - 1;
                indeg[lci] += 1;
            }
        }
    }

    // Topological sort (strongest classes first).
    let mut topo = Vec::with_capacity(nc);
    let mut queue: Vec<usize> = (0..nc).filter(|&ci| indeg[ci] == 0).collect();
    let mut head = 0usize;
    while head < queue.len() {
        let u = queue[head];
        head += 1;
        topo.push(u);
        let mut adj = wins_over[u];
        while adj != 0 {
            let v = adj.trailing_zeros() as usize;
            adj &= adj - 1;
            indeg[v] -= 1;
            if indeg[v] == 0 {
                queue.push(v);
            }
        }
    }
    if topo.len() != nc {
        return false;
    }

    let mut lost_to: Vec<u32> = vec![0; nc];
    for u in 0..nc {
        let mut adj = wins_over[u];
        while adj != 0 {
            let v = adj.trailing_zeros() as usize;
            adj &= adj - 1;
            lost_to[v] |= 1u32 << u;
        }
    }

    // Propagate tight rank bounds (`lo_rk < rk < hi_rk`).
    let mut min_strict_below: Vec<u32> = vec![0; nc];
    for &u in topo.iter().rev() {
        let mut req = min_strict_below[u];
        if let Some(rk) = cls_fixed_rk[u] {
            req = rk;
        } else if !cls_one_card[u].is_empty() {
            let cls_min = cls_one_card[u]
                .iter()
                .filter_map(|(_, comps)| comps.iter().map(|&(_, r)| r).min())
                .max()
                .unwrap_or(board_rk);
            req = req.max(cls_min);
        } else {
            req = req.max(board_rk);
        }
        let mut par = lost_to[u];
        while par != 0 {
            let p = par.trailing_zeros() as usize;
            par &= par - 1;
            min_strict_below[p] = min_strict_below[p].max(req);
        }
    }

    let mut max_strict_above: Vec<u32> = vec![u32::MAX; nc];
    for &u in &topo {
        let mut bound = max_strict_above[u];
        if let Some(rk) = cls_fixed_rk[u] {
            bound = bound.min(rk);
        } else if !cls_one_card[u].is_empty() {
            let cls_max = cls_one_card[u]
                .iter()
                .filter_map(|(_, comps)| comps.iter().map(|&(_, r)| r).max())
                .min()
                .unwrap_or(u32::MAX);
            bound = bound.min(cls_max);
        }
        let mut ch = wins_over[u];
        while ch != 0 {
            let v = ch.trailing_zeros() as usize;
            ch &= ch - 1;
            max_strict_above[v] = max_strict_above[v].min(bound);
        }
    }

    let need_hidden_table = (0..nc).any(|ci| cls_hidden_cnt[ci] > 0);
    let hidden_by_rank: &[(u32, Vec<(u8, u8)>)] = if need_hidden_table {
        hidden_cache.get_or_init(|| {
            let mut by_rk: BTreeMap<u32, Vec<(u8, u8)>> = BTreeMap::new();
            for c1_raw in 0..51u8 {
                if (ctx.dead_mask & (1u64 << (c1_raw as u32))) != 0 {
                    continue;
                }
                for c2_raw in (c1_raw + 1)..52u8 {
                    if (ctx.dead_mask & (1u64 << (c2_raw as u32))) != 0 {
                        continue;
                    }
                    if let Some(rk) = eval_nlh_7([Card(c1_raw), Card(c2_raw)], ctx.board) {
                        by_rk.entry(rk).or_default().push((c1_raw, c2_raw));
                    }
                }
            }
            by_rk.into_iter().rev().collect()
        })
    } else {
        &[]
    };

    // Restrict `topo` to classes that require unknown physical card assignment or impose bounds.
    let mut cls_assigned_rk: Vec<Option<u32>> = vec![None; nc];
    let mut rem_cards_needed: Vec<usize> = vec![0; topo.len() + 1];
    let mut last_unknown_idx: Option<usize> = None;
    for pos in (0..topo.len()).rev() {
        let ci = topo[pos];
        let need_ci = cls_one_card[ci].len() + cls_hidden_cnt[ci] * 2;
        rem_cards_needed[pos] = rem_cards_needed[pos + 1] + need_ci;
        if need_ci > 0 && last_unknown_idx.is_none() {
            last_unknown_idx = Some(pos);
        }
    }
    let last_unknown_pos = last_unknown_idx.unwrap_or(usize::MAX);
    let mut budget: usize = 200_000;

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    enum ShowdownSearchResult {
        Feasible,
        Infeasible,
        Exhausted,
    }

    fn assign_class_hidden_pairs(
        idx: usize,
        need: usize,
        pairs: &[(u8, u8)],
        used_mask: u64,
        is_last_unknown_class: bool,
        step_next: &mut dyn FnMut(u64, &mut usize) -> ShowdownSearchResult,
        budget: &mut usize,
    ) -> ShowdownSearchResult {
        if need == 0 {
            return step_next(used_mask, budget);
        }
        if (52usize.saturating_sub(used_mask.count_ones() as usize)) < need * 2 {
            return ShowdownSearchResult::Infeasible;
        }
        if *budget == 0 {
            return ShowdownSearchResult::Exhausted;
        }
        *budget -= 1;

        let Some(match_mask) = edmonds_find_matching(&pairs[idx..], used_mask, need) else {
            return ShowdownSearchResult::Infeasible;
        };

        let r_match = step_next(used_mask | match_mask, budget);
        if r_match == ShowdownSearchResult::Feasible || is_last_unknown_class {
            return r_match;
        }
        if *budget == 0 {
            return ShowdownSearchResult::Exhausted;
        }

        let any_exhausted = r_match == ShowdownSearchResult::Exhausted;
        for pos in idx..pairs.len() {
            if *budget == 0 {
                return ShowdownSearchResult::Exhausted;
            }
            let (c1, c2) = pairs[pos];
            let m = (1u64 << (c1 as u32)) | (1u64 << (c2 as u32));
            if (used_mask & m) != 0 {
                continue;
            }
            match assign_class_hidden_pairs(
                pos + 1,
                need - 1,
                pairs,
                used_mask | m,
                is_last_unknown_class,
                step_next,
                budget,
            ) {
                ShowdownSearchResult::Feasible => return ShowdownSearchResult::Feasible,
                ShowdownSearchResult::Exhausted => return ShowdownSearchResult::Exhausted,
                ShowdownSearchResult::Infeasible => {}
            }
        }
        if any_exhausted {
            ShowdownSearchResult::Exhausted
        } else {
            ShowdownSearchResult::Infeasible
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn assign_class_cards(
        rk: u32,
        one_card_idx: usize,
        one_cards: &[(u8, Vec<(u8, u32)>)],
        hidden_cnt: usize,
        is_last_unknown_class: bool,
        hidden_by_rank: &[(u32, Vec<(u8, u8)>)],
        used_mask: u64,
        step_next_class: &mut dyn FnMut(u64, &mut usize) -> ShowdownSearchResult,
        budget: &mut usize,
    ) -> ShowdownSearchResult {
        let rem_here = one_cards.len().saturating_sub(one_card_idx) + hidden_cnt * 2;
        if (52usize.saturating_sub(used_mask.count_ones() as usize)) < rem_here {
            return ShowdownSearchResult::Infeasible;
        }
        if *budget == 0 {
            return ShowdownSearchResult::Exhausted;
        }
        if one_card_idx == one_cards.len() {
            if hidden_cnt == 0 {
                return step_next_class(used_mask, budget);
            }
            let Ok(hidx) = hidden_by_rank.binary_search_by(|(r, _)| rk.cmp(r)) else {
                return ShowdownSearchResult::Infeasible;
            };
            let pairs = &hidden_by_rank[hidx].1;
            return assign_class_hidden_pairs(
                0,
                hidden_cnt,
                pairs,
                used_mask,
                is_last_unknown_class,
                step_next_class,
                budget,
            );
        }
        let comps = &one_cards[one_card_idx].1;
        let mut any_exhausted = false;
        for &(c2_raw, crk) in comps {
            if crk != rk {
                continue;
            }
            let bit = 1u64 << (c2_raw as u32);
            if (used_mask & bit) != 0 {
                continue;
            }
            if *budget == 0 {
                return ShowdownSearchResult::Exhausted;
            }
            *budget -= 1;
            match assign_class_cards(
                rk,
                one_card_idx + 1,
                one_cards,
                hidden_cnt,
                is_last_unknown_class,
                hidden_by_rank,
                used_mask | bit,
                step_next_class,
                budget,
            ) {
                ShowdownSearchResult::Feasible => return ShowdownSearchResult::Feasible,
                ShowdownSearchResult::Exhausted => {
                    any_exhausted = true;
                    if *budget == 0 {
                        return ShowdownSearchResult::Exhausted;
                    }
                }
                ShowdownSearchResult::Infeasible => {}
            }
        }
        if any_exhausted {
            ShowdownSearchResult::Exhausted
        } else {
            ShowdownSearchResult::Infeasible
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dfs_classes(
        pos: usize,
        topo: &[usize],
        cls_fixed_rk: &[Option<u32>],
        cls_one_card: &[Vec<(u8, Vec<(u8, u32)>)>],
        cls_hidden_cnt: &[usize],
        rem_cards_needed: &[usize],
        last_unknown_pos: usize,
        lost_to: &[u32],
        min_strict_below: &[u32],
        max_strict_above: &[u32],
        hidden_by_rank: &[(u32, Vec<(u8, u8)>)],
        cls_assigned_rk: &mut [Option<u32>],
        used_mask: u64,
        budget: &mut usize,
    ) -> ShowdownSearchResult {
        if pos == topo.len() {
            return ShowdownSearchResult::Feasible;
        }
        if (52usize.saturating_sub(used_mask.count_ones() as usize)) < rem_cards_needed[pos] {
            return ShowdownSearchResult::Infeasible;
        }
        if *budget == 0 {
            return ShowdownSearchResult::Exhausted;
        }
        let ci = topo[pos];
        let mut hi_bound = max_strict_above[ci];
        let mut pm = lost_to[ci];
        while pm != 0 {
            let p = pm.trailing_zeros() as usize;
            pm &= pm - 1;
            if let Some(prk) = cls_assigned_rk[p] {
                hi_bound = hi_bound.min(prk);
            }
        }
        let lo_bound = min_strict_below[ci];
        if lo_bound >= hi_bound {
            return ShowdownSearchResult::Infeasible;
        }

        let mut cand_rks: Vec<u32> = if let Some(rk) = cls_fixed_rk[ci] {
            if rk > lo_bound && rk < hi_bound {
                vec![rk]
            } else {
                Vec::new()
            }
        } else if !cls_one_card[ci].is_empty() {
            let mut rks: Vec<u32> = cls_one_card[ci][0]
                .1
                .iter()
                .filter_map(|&(_, r)| (r > lo_bound && r < hi_bound).then_some(r))
                .collect();
            rks.sort_unstable();
            rks.dedup();
            rks.reverse();
            rks
        } else if cls_hidden_cnt[ci] > 0 {
            hidden_by_rank
                .iter()
                .filter_map(|(r, _)| (*r > lo_bound && *r < hi_bound).then_some(*r))
                .collect()
        } else {
            return ShowdownSearchResult::Infeasible;
        };

        let is_last_unknown = pos >= last_unknown_pos;
        let mut any_exhausted = false;
        for rk in cand_rks.drain(..) {
            if *budget == 0 {
                return ShowdownSearchResult::Exhausted;
            }
            cls_assigned_rk[ci] = Some(rk);
            let res = assign_class_cards(
                rk,
                0,
                &cls_one_card[ci],
                cls_hidden_cnt[ci],
                is_last_unknown,
                hidden_by_rank,
                used_mask,
                &mut |next_mask, b| {
                    dfs_classes(
                        pos + 1,
                        topo,
                        cls_fixed_rk,
                        cls_one_card,
                        cls_hidden_cnt,
                        rem_cards_needed,
                        last_unknown_pos,
                        lost_to,
                        min_strict_below,
                        max_strict_above,
                        hidden_by_rank,
                        cls_assigned_rk,
                        next_mask,
                        b,
                    )
                },
                budget,
            );
            cls_assigned_rk[ci] = None;
            match res {
                ShowdownSearchResult::Feasible => return ShowdownSearchResult::Feasible,
                ShowdownSearchResult::Exhausted => {
                    any_exhausted = true;
                    if *budget == 0 {
                        return ShowdownSearchResult::Exhausted;
                    }
                }
                ShowdownSearchResult::Infeasible => {}
            }
        }
        if any_exhausted {
            ShowdownSearchResult::Exhausted
        } else {
            ShowdownSearchResult::Infeasible
        }
    }

    matches!(
        dfs_classes(
            0,
            &topo,
            &cls_fixed_rk,
            &cls_one_card,
            &cls_hidden_cnt,
            &rem_cards_needed,
            last_unknown_pos,
            &lost_to,
            &min_strict_below,
            &max_strict_above,
            hidden_by_rank,
            &mut cls_assigned_rk,
            ctx.dead_mask,
            &mut budget,
        ),
        ShowdownSearchResult::Feasible
    )
}

#[allow(clippy::too_many_arguments)]
pub fn check_joint_payout_feasibility_and_resolve_net(
    layers: &[ExactPotLayer],
    collected: &[Units],
    explicit_seat_layer: &[(usize, usize, Units)],
    fees: Units,
    splash_dropped: Units,
    chip_tolerance: Units,
    is_chip_currency: bool,
    declared: Option<DeclaredPotBreakdown<'_>>,
    nlh_showdown_ranks: Option<&[Option<u32>]>,
    showdown_ctx: Option<&NlhShowdownContext>,
) -> Result<(bool, Option<Vec<Units>>), Units> {
    let eff_ranks = showdown_ctx
        .map(|ctx| ctx.ranks.as_slice())
        .or(nlh_showdown_ranks);
    if layers.is_empty() {
        return Ok((false, None));
    }
    let alloc_tol = if fees > 0 || splash_dropped > 0 {
        chip_tolerance
    } else {
        0
    };
    check_payout_allocation_feasible(layers, collected, splash_dropped, alloc_tol)?;

    let n_layers = layers.len();
    let n_seats = collected.len().min(32);
    let splash_bonus = splash_dropped.max(0);

    let mut eff_g_all = vec![0i128; n_layers];
    for (r, l) in layers.iter().enumerate() {
        eff_g_all[r] = l.gross_units as i128 + if r == 0 { splash_bonus as i128 } else { 0 };
    }

    let mut explicit_per_layer = vec![0i128; n_layers];
    let mut explicit_cnt_per_layer = vec![0usize; n_layers];
    let mut explicit_per_seat = vec![0i128; n_seats];
    for &(s, r, amt) in explicit_seat_layer {
        if amt <= 0 {
            continue;
        }
        if r >= n_layers || s >= n_seats || collected[s] <= 0 {
            return Err(amt);
        }
        if (layers[r].eligible_mask & (1u32 << s)) == 0 {
            return Err(amt);
        }
        explicit_per_layer[r] += amt as i128;
        explicit_cnt_per_layer[r] += 1;
        explicit_per_seat[s] += amt as i128;
    }
    for s in 0..n_seats {
        if explicit_per_seat[s] > collected[s] as i128 {
            return Err((explicit_per_seat[s] - collected[s] as i128) as Units);
        }
    }
    for r in 0..n_layers {
        let tol_r = if fees > 0 || (r == 0 && splash_bonus > 0) {
            chip_tolerance as i128
        } else {
            0
        };
        if explicit_per_layer[r] > eff_g_all[r] + tol_r {
            return Err((explicit_per_layer[r] - eff_g_all[r]) as Units);
        }
    }
    for s in 0..n_seats {
        let untagged = collected[s] as i128 - explicit_per_seat[s];
        if untagged <= 0 {
            continue;
        }
        let bit = 1u32 << s;
        let rem_cap: i128 = (0..n_layers)
            .filter(|&r| (layers[r].eligible_mask & bit) != 0)
            .map(|r| (eff_g_all[r] - explicit_per_layer[r]).max(0))
            .sum();
        if untagged > rem_cap + (alloc_tol as i128) {
            return Err((untagged - rem_cap) as Units);
        }
    }

    let w_seats: Vec<usize> = (0..n_seats).filter(|&s| collected[s] > 0).collect();
    if w_seats.is_empty() {
        return Ok((false, None));
    }

    let fees_nn = fees.max(0) as i128;
    let total_gross: i128 = eff_g_all.iter().sum();
    let total_net: i128 = (total_gross - fees_nn).max(0);
    let mut w_mask = 0u32;
    for &s in &w_seats {
        w_mask |= 1u32 << s;
    }
    let mut explicit_all = [[0 as Units; MAX_EXACT_LAYERS]; 32];
    for &(s, r, amt) in explicit_seat_layer {
        if amt > 0 && r < n_layers && r < MAX_EXACT_LAYERS && s < 32 {
            explicit_all[s][r] += amt;
        }
    }

    if n_layers > MAX_EXACT_LAYERS {
        return Err(1);
    }

    // Partition winners by exact layer-eligibility signature `sig(s)`. On a single board,
    // two winners with identical eligibility must tie and win the exact same set of layers,
    // reducing 11..32-way ties to at most `n_layers <= MAX_EXACT_LAYERS` equivalence classes.
    let mut eq_classes: Vec<(u32, u32)> = Vec::with_capacity(w_seats.len().min(n_layers));
    for &s in &w_seats {
        let mut sig = 0u32;
        for (r, l) in layers.iter().enumerate() {
            if r < 32 && (l.eligible_mask & (1u32 << s)) != 0 {
                sig |= 1u32 << r;
            }
        }
        if sig == 0 {
            return Err(collected[s]);
        }
        if let Some((_, mask)) = eq_classes.iter_mut().find(|(esig, _)| *esig == sig) {
            *mask |= 1u32 << s;
        } else {
            eq_classes.push((sig, 1u32 << s));
        }
    }

    if let Some(ranks) = eff_ranks {
        for &(_, cls_mask) in &eq_classes {
            if cls_mask.count_ones() >= 2
                && resolve_tie_group_rank(cls_mask, ranks, showdown_ctx).is_none()
            {
                return Err(1);
            }
        }
    }

    let mut eff_g = [0i128; MAX_EXACT_LAYERS];
    let mut forced = [0u32; MAX_EXACT_LAYERS];
    let mut elig_w = [0u32; MAX_EXACT_LAYERS];
    let explicit = explicit_all;
    for &(s, r, amt) in explicit_seat_layer {
        if amt > 0 {
            forced[r] |= 1u32 << s;
        }
    }
    for r in 0..n_layers {
        eff_g[r] = eff_g_all[r];
        elig_w[r] = w_mask & layers[r].eligible_mask;
        if eff_g[r] > 0 && elig_w[r] == 0 {
            return Err(eff_g[r].min(i64::MAX as i128) as Units);
        }
    }

    let odd_chip_q = infer_odd_chip_quantum(
        &eff_g,
        &w_seats,
        collected,
        &explicit,
        fees_nn,
        n_layers,
        chip_tolerance,
        is_chip_currency,
    );
    let split_q = odd_chip_q.max(1);
    let mut declared_net_layers: Option<[i128; MAX_EXACT_LAYERS]> = None;
    let mut partial_net_layers: Option<[Option<i128>; MAX_EXACT_LAYERS]> = None;
    match classify_declared_pot_layers(
        &eff_g[..n_layers],
        fees_nn,
        splash_bonus as i128,
        chip_tolerance,
        declared,
    ) {
        ClassifiedDeclaredPots::Invalid(excess) => return Err(excess.max(1)),
        ClassifiedDeclaredPots::Net(v) => {
            let mut dec_arr = [0i128; MAX_EXACT_LAYERS];
            for (r, &amt) in v.iter().enumerate().take(n_layers) {
                dec_arr[r] = amt as i128;
            }
            declared_net_layers = Some(dec_arr);
        }
        ClassifiedDeclaredPots::PartialNet(v) => {
            let mut part_arr = [None; MAX_EXACT_LAYERS];
            for (r, opt) in v.iter().enumerate().take(n_layers) {
                part_arr[r] = opt.map(|a| a as i128);
            }
            partial_net_layers = Some(part_arr);
        }
        ClassifiedDeclaredPots::Gross | ClassifiedDeclaredPots::None => {}
    }

    let mut l3_candidates: Vec<[i128; MAX_EXACT_LAYERS]> = Vec::new();
    if fees_nn > 0 && n_layers >= 3 {
        if let Some(pnet) = partial_net_layers {
            let mut partial_u: Vec<Option<Units>> = Vec::with_capacity(n_layers);
            for r in 0..n_layers {
                partial_u.push(pnet[r].map(|v| v.clamp(0, i64::MAX as i128) as Units));
            }
            if let Some(exp_res) = resolve_partial_declared_net_layers_with_floors(
                &eff_g[..n_layers],
                fees_nn,
                splash_bonus as i128,
                &partial_u,
                &explicit_per_layer,
            ) {
                let mut arr = [0i128; MAX_EXACT_LAYERS];
                for (r, &v) in exp_res.iter().enumerate().take(n_layers) {
                    arr[r] = v as i128;
                }
                l3_candidates.push(arr);
            }
            let mut base = eff_g;
            let mut unpinned_gross = 0i128;
            let mut pinned_used = 0i128;
            for r in 0..n_layers {
                if let Some(v) = pnet[r] {
                    base[r] = v;
                    pinned_used += eff_g[r] - v;
                } else {
                    unpinned_gross += eff_g[r];
                }
            }
            let rem_fees = (fees_nn - pinned_used).max(0);
            if unpinned_gross > 0 {
                let mut prop = base;
                let unpinned_net = (unpinned_gross - rem_fees).max(0);
                for r in 0..n_layers {
                    if pnet[r].is_none() {
                        prop[r] = (eff_g[r] * unpinned_net) / unpinned_gross;
                    }
                }
                l3_candidates.push(prop);
            }
            let mut wf_main = base;
            let mut rem = rem_fees;
            for r in 0..n_layers {
                if pnet[r].is_none() {
                    let d = rem.min(wf_main[r]);
                    wf_main[r] -= d;
                    rem -= d;
                }
            }
            l3_candidates.push(wf_main);
            let mut wf_side = base;
            let mut rem_s = rem_fees;
            for r in (0..n_layers).rev() {
                if pnet[r].is_none() {
                    let d = rem_s.min(wf_side[r]);
                    wf_side[r] -= d;
                    rem_s -= d;
                }
            }
            l3_candidates.push(wf_side);
        } else {
            let mut prop = [0i128; MAX_EXACT_LAYERS];
            if total_gross > 0 {
                for r in 0..n_layers {
                    prop[r] = (eff_g[r] * total_net) / total_gross;
                }
            }
            l3_candidates.push(prop);

            let mut wf_main = eff_g;
            let mut rem = fees_nn;
            for r in 0..n_layers {
                let d = rem.min(wf_main[r]);
                wf_main[r] -= d;
                rem -= d;
            }
            l3_candidates.push(wf_main);

            let mut wf_side = eff_g;
            let mut rem_s = fees_nn;
            for r in (0..n_layers).rev() {
                let d = rem_s.min(wf_side[r]);
                wf_side[r] -= d;
                rem_s -= d;
            }
            l3_candidates.push(wf_side);

            if let Some(dec_vec) = declared_net_layers {
                l3_candidates.push(dec_vec);
            }
        }
    }

    let check_subsets = |subsets: &[u32; MAX_EXACT_LAYERS]| -> bool {
        // Single-board weak-order consistency across nested pot layers (`elig(q) ⊆ elig(r)`).
        for r in 0..n_layers {
            let wr = subsets[r];
            if wr == 0 {
                continue;
            }
            for q in (r + 1)..n_layers {
                let wq = subsets[q];
                if wq == 0 {
                    continue;
                }
                if (layers[q].eligible_mask & !layers[r].eligible_mask) == 0 {
                    let overlap = wr & layers[q].eligible_mask;
                    if overlap != 0 && wq != overlap {
                        return false;
                    }
                }
            }
        }
        if fees_nn == 0 {
            return verify_fixed_net_assignment(
                n_layers,
                &eff_g[..n_layers],
                &subsets[..n_layers],
                &w_seats,
                collected,
                &explicit,
                0,
                splash_dropped,
                chip_tolerance,
                is_chip_currency,
            );
        }
        // When a complete per-layer net pot breakdown reconciles to net total (distinct from gross),
        // enforce exact allocation against `dec_net` before unconstrained raked-layer solvers.
        if let Some(dec_net) = declared_net_layers {
            let total_col: i128 = w_seats.iter().map(|&s| collected[s] as i128).sum();
            let dec_sum: i128 = dec_net[..n_layers].iter().sum();
            let any_split = (0..n_layers).any(|r| subsets[r].count_ones() >= 2);
            if n_layers == 1 && splash_dropped == 0 && total_col != dec_sum {
                return false;
            }
            if total_col == dec_sum {
                return verify_fixed_net_assignment(
                    n_layers,
                    &dec_net[..n_layers],
                    &subsets[..n_layers],
                    &w_seats,
                    collected,
                    &explicit,
                    0,
                    0,
                    chip_tolerance,
                    is_chip_currency,
                );
            }
            if total_col < dec_sum && splash_dropped == 0 {
                let denom_q: i128 = if is_chip_currency || chip_tolerance >= crate::UNIT_SCALE {
                    crate::UNIT_SCALE as i128
                } else {
                    100
                };
                let mut indiv_rems = [0i128; MAX_EXACT_LAYERS];
                let mut total_indiv_cap: i128 = 0;
                for r in 0..n_layers {
                    let kr = subsets[r].count_ones() as i128;
                    if kr >= 2 {
                        let rem = (dec_net[r] % denom_q)
                            + ((dec_net[r] / denom_q) % kr) * denom_q;
                        let capped = rem.min(dec_net[r]).max(0);
                        if capped > 0 {
                            indiv_rems[r] = capped;
                            total_indiv_cap += capped;
                        }
                    }
                }
                let deficit = dec_sum - total_col;
                if any_split && deficit > 0 && deficit <= total_indiv_cap {
                    let mut adj = [0i128; MAX_EXACT_LAYERS];
                    for r in 0..n_layers {
                        adj[r] = dec_net[r];
                    }
                    #[allow(clippy::too_many_arguments)]
                    fn search_indiv_drop(
                        r: usize,
                        n_layers: usize,
                        rem_deficit: i128,
                        indiv_rems: &[i128; MAX_EXACT_LAYERS],
                        adj: &mut [i128; MAX_EXACT_LAYERS],
                        subsets: &[u32],
                        w_seats: &[usize],
                        collected: &[Units],
                        explicit: &[[Units; MAX_EXACT_LAYERS]],
                        chip_tolerance: Units,
                        is_chip_currency: bool,
                        denom_q: i128,
                    ) -> bool {
                        if rem_deficit == 0 {
                            return verify_fixed_net_assignment(
                                n_layers,
                                &adj[..n_layers],
                                &subsets[..n_layers],
                                w_seats,
                                collected,
                                explicit,
                                0,
                                0,
                                chip_tolerance,
                                is_chip_currency,
                            );
                        }
                        if r == n_layers {
                            return false;
                        }
                        let cap = indiv_rems[r].min(rem_deficit);
                        if cap == 0 {
                            return search_indiv_drop(
                                r + 1,
                                n_layers,
                                rem_deficit,
                                indiv_rems,
                                adj,
                                subsets,
                                w_seats,
                                collected,
                                explicit,
                                chip_tolerance,
                                is_chip_currency,
                                denom_q,
                            );
                        }
                        let sub_rem = indiv_rems[r] % denom_q;
                        let whole_rem = indiv_rems[r] - sub_rem;
                        let max_steps = (whole_rem / denom_q).min(16);
                        let mut drops = Vec::with_capacity(((max_steps as usize) + 1) * 2);
                        drops.push(0);
                        if sub_rem > 0 && sub_rem <= rem_deficit {
                            drops.push(sub_rem);
                        }
                        for step in 1..=max_steps {
                            let base_d = step * denom_q;
                            if base_d <= rem_deficit {
                                drops.push(base_d);
                            }
                            if sub_rem > 0 {
                                let with_sub = base_d + sub_rem;
                                if with_sub <= rem_deficit {
                                    drops.push(with_sub);
                                }
                            }
                        }
                        for d in drops {
                            if d <= rem_deficit && adj[r] >= d {
                                adj[r] -= d;
                                let ok = search_indiv_drop(
                                    r + 1,
                                    n_layers,
                                    rem_deficit - d,
                                    indiv_rems,
                                    adj,
                                    subsets,
                                    w_seats,
                                    collected,
                                    explicit,
                                    chip_tolerance,
                                    is_chip_currency,
                                    denom_q,
                                );
                                adj[r] += d;
                                if ok {
                                    return true;
                                }
                            }
                        }
                        false
                    }
                    return search_indiv_drop(
                        0,
                        n_layers,
                        deficit,
                        &indiv_rems,
                        &mut adj,
                        subsets,
                        &w_seats,
                        collected,
                        &explicit,
                        chip_tolerance,
                        is_chip_currency,
                        denom_q,
                    );
                }
                return false;
            }
            if splash_dropped > 0 && total_col < dec_sum && (dec_sum - total_col) <= split_q {
                let dec_loss = (dec_sum - total_col) as Units;
                return verify_fixed_net_assignment(
                    n_layers,
                    &dec_net[..n_layers],
                    &subsets[..n_layers],
                    &w_seats,
                    collected,
                    &explicit,
                    dec_loss,
                    splash_dropped,
                    chip_tolerance,
                    is_chip_currency,
                );
            }
            if splash_dropped > 0 && total_col > dec_sum && (total_col - dec_sum) <= split_q {
                return verify_fixed_net_assignment(
                    n_layers,
                    &dec_net[..n_layers],
                    &subsets[..n_layers],
                    &w_seats,
                    collected,
                    &explicit,
                    ((total_col - dec_sum) as Units).max(1),
                    splash_dropped,
                    chip_tolerance,
                    is_chip_currency,
                );
            }
            return false;
        }
        if let Some(pnet) = partial_net_layers {
            let mut eff_g_pin = eff_g;
            let mut pinned_used = 0i128;
            for r in 0..n_layers {
                if let Some(v) = pnet[r] {
                    eff_g_pin[r] = v;
                    pinned_used += eff_g[r] - v;
                }
            }
            let rem_fees = fees_nn - pinned_used;
            if rem_fees < 0 && splash_dropped == 0 {
                return false;
            }
            let rem_fees_u = rem_fees.clamp(0, i64::MAX as i128) as Units;
            if rem_fees_u == 0 {
                return verify_fixed_net_assignment(
                    n_layers,
                    &eff_g_pin[..n_layers],
                    &subsets[..n_layers],
                    &w_seats,
                    collected,
                    &explicit,
                    0,
                    if pnet[0].is_some() { 0 } else { splash_dropped },
                    chip_tolerance,
                    is_chip_currency,
                );
            }
            match verify_raked_laminar_discrete_exact(
                n_layers,
                &eff_g,
                Some(&pnet),
                subsets,
                &w_seats,
                collected,
                &explicit,
                rem_fees_u,
                if pnet[0].is_some() { 0 } else { splash_dropped },
                split_q,
            ) {
                DiscreteExactResult::Resolved(exact) => return exact,
                DiscreteExactResult::NotApplicable => {}
            }
            if let Some(exact) = verify_multi_layer_raked_laminar(
                n_layers,
                &eff_g,
                Some(&pnet),
                subsets,
                &w_seats,
                collected,
                &explicit,
                fees,
                splash_dropped,
                split_q,
            ) {
                return exact;
            }
            for net_cand in &l3_candidates {
                if verify_fixed_net_assignment(
                    n_layers,
                    &net_cand[..n_layers],
                    &subsets[..n_layers],
                    &w_seats,
                    collected,
                    &explicit,
                    rem_fees_u,
                    if pnet[0].is_some() { 0 } else { splash_dropped },
                    chip_tolerance,
                    is_chip_currency,
                ) {
                    return true;
                }
            }
            return false;
        }
        // Enforce discrete integer-quantum feasibility across all raked laminar layers (`1..=MAX_EXACT_LAYERS`)
        // before falling back to interval heuristics for unaligned/branching layouts.
        match verify_raked_laminar_discrete_exact(
            n_layers,
            &eff_g,
            None,
            subsets,
            &w_seats,
            collected,
            &explicit,
            fees,
            splash_dropped,
            split_q,
        ) {
            DiscreteExactResult::Resolved(exact) => return exact,
            DiscreteExactResult::NotApplicable => {}
        }
        // In unaligned fallbacks, no seat can exceed the sum of rounded-up payment-quantum gross
        // shares of the layers it wins (`eff_g[0]` already includes `splash_dropped`).
        for &s in &w_seats {
            let mut max_seat_gross = 0i128;
            for r in 0..n_layers {
                let wr = subsets[r];
                if (wr & (1u32 << s)) != 0 {
                    let kr = wr.count_ones() as i128;
                    if kr > 0 {
                        let eff_q = (eff_g[r] + split_q - 1) / split_q;
                        let max_share_q = (eff_q + kr - 1) / kr;
                        max_seat_gross += max_share_q * split_q;
                    }
                }
            }
            if (collected[s] as i128) > max_seat_gross {
                return false;
            }
        }
        if n_layers == 1 {
            let net0 = [total_net];
            return verify_fixed_net_assignment(
                1,
                &net0,
                &subsets[..1],
                &w_seats,
                collected,
                &explicit,
                fees,
                splash_dropped,
                chip_tolerance,
                is_chip_currency,
            );
        }
        if n_layers == 2 {
            return verify_two_layer_raked_interval(
                &eff_g,
                subsets,
                &w_seats,
                collected,
                &explicit,
                fees,
                splash_dropped,
                split_q,
            );
        }
        if let Some(exact) = verify_multi_layer_raked_laminar(
            n_layers,
            &eff_g,
            None,
            subsets,
            &w_seats,
            collected,
            &explicit,
            fees,
            splash_dropped,
            split_q,
        ) {
            return exact;
        }
        for net_cand in &l3_candidates {
            if verify_fixed_net_assignment(
                n_layers,
                &net_cand[..n_layers],
                &subsets[..n_layers],
                &w_seats,
                collected,
                &explicit,
                fees,
                splash_dropped,
                chip_tolerance,
                is_chip_currency,
            ) {
                return true;
            }
        }
        false
    };

    // Exact single-board weak-order partition for nested layers (`elig[r] <= elig[r-1]`).
    // Classes sorted ascending by `top_layer` MUST satisfy `rank(0) >= rank(1) >= ... >= rank(m-1)`,
    // so every valid payout corresponds to a partition of `0..m` into contiguous tie-blocks.
    let is_nested = (0..n_layers).all(|r| eff_g[r] > 0)
        && (1..n_layers).all(|r| (layers[r].eligible_mask & !layers[r - 1].eligible_mask) == 0)
        && eq_classes.iter().all(|&(sig, _)| {
            let top = (31 - sig.leading_zeros()) as usize;
            top < n_layers && (sig as u64) == ((1u64 << (top + 1)) - 1)
        });
    if is_nested {
        let mut sorted_cls: Vec<(usize, u32)> = eq_classes
            .iter()
            .map(|&(sig, mask)| ((31 - sig.leading_zeros()) as usize, mask))
            .collect();
        sorted_cls.sort_unstable_by_key(|&(top, _)| top);
        if sorted_cls.last().is_some_and(|&(top, _)| top == n_layers - 1) {
            let class_rk: Vec<Option<u32>> = sorted_cls
                .iter()
                .map(|&(_, mask)| {
                    eff_ranks.and_then(|ranks| {
                        let mut s_m = mask;
                        while s_m != 0 {
                            let s = s_m.trailing_zeros() as usize;
                            s_m &= s_m - 1;
                            if let Some(rk) = ranks.get(s).copied().flatten() {
                                return Some(rk);
                            }
                        }
                        None
                    })
                })
                .collect();

            #[allow(clippy::too_many_arguments)]
            fn search_nested_blocks(
                start_ci: usize,
                prev_block_rk: Option<u32>,
                require_split: bool,
                sorted_cls: &[(usize, u32)],
                class_rk: &[Option<u32>],
                layers: &[ExactPotLayer],
                n_layers: usize,
                eff_g: &[i128; MAX_EXACT_LAYERS],
                fees_nn: i128,
                splash_dropped: Units,
                split_q: i128,
                forced: &[u32; MAX_EXACT_LAYERS],
                collected: &[Units],
                eff_ranks: Option<&[Option<u32>]>,
                showdown_ctx: Option<&NlhShowdownContext>,
                chosen: &mut [u32; MAX_EXACT_LAYERS],
                check_fn: &dyn Fn(&[u32; MAX_EXACT_LAYERS]) -> bool,
            ) -> bool {
                let m = sorted_cls.len();
                if start_ci == m {
                    let any_split = (0..n_layers).any(|r| chosen[r].count_ones() >= 2);
                    return (!require_split || any_split) && check_fn(chosen);
                }
                let layer_lo = if start_ci == 0 {
                    0
                } else {
                    sorted_cls[start_ci - 1].0 + 1
                };
                let max_end = if !require_split { start_ci + 1 } else { m };
                for end_ci in start_ci..max_end {
                    let layer_hi = sorted_cls[end_ci].0;
                    if !require_split {
                        if sorted_cls[start_ci..=end_ci]
                            .iter()
                            .any(|&(_, mask)| mask.count_ones() >= 2)
                        {
                            continue;
                        }
                    }

                    // Showdown ranks inside one tie-block must agree (including 1-card partial hands)
                    // and sit strictly below `prev_block_rk`.
                    let mut blk_mask_all = 0u32;
                    for j in start_ci..=end_ci {
                        blk_mask_all |= sorted_cls[j].1;
                    }
                    let blk_rk = if let Some(ranks) = eff_ranks {
                        let Some(rk_opt) =
                            resolve_tie_group_rank(blk_mask_all, ranks, showdown_ctx)
                        else {
                            break;
                        };
                        if let (Some(pr), Some(ctx)) = (prev_block_rk, showdown_ctx) {
                            if rk_opt.is_none() {
                                let mut pm = blk_mask_all;
                                let mut can_lose = true;
                                while pm != 0 {
                                    let s = pm.trailing_zeros() as usize;
                                    pm &= pm - 1;
                                    if !can_seat_lose_to_rank(ctx, s, pr) {
                                        can_lose = false;
                                        break;
                                    }
                                }
                                if !can_lose {
                                    continue;
                                }
                            }
                        }
                        rk_opt
                    } else {
                        let mut found: Option<u32> = None;
                        let mut rk_ok = true;
                        for j in start_ci..=end_ci {
                            if let Some(rk) = class_rk[j] {
                                if let Some(prk) = found {
                                    if prk != rk {
                                        rk_ok = false;
                                        break;
                                    }
                                } else {
                                    found = Some(rk);
                                }
                            }
                        }
                        if !rk_ok {
                            break;
                        }
                        found
                    };
                    if let (Some(pr), Some(br)) = (prev_block_rk, blk_rk) {
                        if br >= pr {
                            continue;
                        }
                    }

                    // Assign `chosen[r]` for every layer in `layer_lo..=layer_hi`.
                    let mut layers_ok = true;
                    for r in layer_lo..=layer_hi {
                        let mut sub = 0u32;
                        for j in start_ci..=end_ci {
                            if sorted_cls[j].0 >= r {
                                sub |= sorted_cls[j].1;
                            }
                        }
                        if !require_split && sub.count_ones() >= 2 {
                            layers_ok = false;
                            break;
                        }
                        if (sub & forced[r]) != forced[r] {
                            layers_ok = false;
                            break;
                        }
                        if let Some(ranks) = eff_ranks {
                            if !layer_winners_beat_losers_with_ranks(
                                layers[r].eligible_mask,
                                sub,
                                blk_rk,
                                ranks,
                                showdown_ctx,
                            ) {
                                layers_ok = false;
                                break;
                            }
                        }
                        chosen[r] = sub;
                    }
                    if !layers_ok {
                        continue;
                    }

                    // Each seat in classes `start_ci..=end_ci` wins strictly within `layer_lo..=top(j)`.
                    let mut blk_lo = [0i128; 32];
                    let mut blk_hi = [0i128; 32];
                    let mut blk_mask = 0u32;
                    for r in layer_lo..=layer_hi {
                        let sub = chosen[r];
                        let k = sub.count_ones() as i128;
                        if k == 0 {
                            continue;
                        }
                        let min_net_r = (eff_g[r] - fees_nn).max(0);
                        let split_tol = if k >= 2 || (r == 0 && splash_dropped > 0) {
                            split_q
                        } else {
                            0
                        };
                        let share_lo = ((min_net_r / k) - split_tol).max(0);
                        let share_hi = ((eff_g[r] + k - 1) / k) + split_tol;
                        let mut sm = sub;
                        while sm != 0 {
                            let s = sm.trailing_zeros() as usize;
                            sm &= sm - 1;
                            blk_lo[s] += share_lo;
                            blk_hi[s] += share_hi;
                            blk_mask |= 1u32 << s;
                        }
                    }
                    let mut bounds_ok = true;
                    let mut bm = blk_mask;
                    while bm != 0 {
                        let s = bm.trailing_zeros() as usize;
                        bm &= bm - 1;
                        let col_s = collected[s] as i128;
                        if col_s < blk_lo[s] || col_s > blk_hi[s] {
                            bounds_ok = false;
                            break;
                        }
                    }
                    if !bounds_ok {
                        continue;
                    }

                    let next_prev_rk = blk_rk.or(prev_block_rk);
                    if search_nested_blocks(
                        end_ci + 1,
                        next_prev_rk,
                        require_split,
                        sorted_cls,
                        class_rk,
                        layers,
                        n_layers,
                        eff_g,
                        fees_nn,
                        splash_dropped,
                        split_q,
                        forced,
                        collected,
                        eff_ranks,
                        showdown_ctx,
                        chosen,
                        check_fn,
                    ) {
                        return true;
                    }
                }
                false
            }

            let resolve_net_for_chosen = |chosen_arr: &[u32; MAX_EXACT_LAYERS]| -> Option<Vec<Units>> {
                let pnet = partial_net_layers?;
                resolve_feasible_partial_net_layers(
                    n_layers,
                    &eff_g[..n_layers],
                    fees_nn,
                    splash_bonus as i128,
                    splash_dropped,
                    &pnet[..n_layers],
                    chosen_arr,
                    &w_seats,
                    collected,
                    &explicit,
                    chip_tolerance,
                    is_chip_currency,
                )
            };

            let hidden_by_rank_cache: std::sync::OnceLock<Vec<(u32, Vec<(u8, u8)>)>> =
                std::sync::OnceLock::new();
            let mut chosen = [0u32; MAX_EXACT_LAYERS];
            let check_nested_ok = |subsets: &[u32; MAX_EXACT_LAYERS]| -> bool {
                check_subsets(subsets)
                    && verify_global_showdown_card_assignment(
                        n_layers,
                        layers,
                        subsets,
                        eff_ranks,
                        showdown_ctx,
                        &hidden_by_rank_cache,
                    )
                    && (partial_net_layers.is_none() || resolve_net_for_chosen(subsets).is_some())
            };
            if search_nested_blocks(
                0,
                None,
                false,
                &sorted_cls,
                &class_rk,
                layers,
                n_layers,
                &eff_g,
                fees_nn,
                splash_dropped,
                split_q,
                &forced,
                collected,
                eff_ranks,
                showdown_ctx,
                &mut chosen,
                &check_nested_ok,
            ) {
                return Ok((false, resolve_net_for_chosen(&chosen)));
            }
            chosen.fill(0);
            if search_nested_blocks(
                0,
                None,
                true,
                &sorted_cls,
                &class_rk,
                layers,
                n_layers,
                &eff_g,
                fees_nn,
                splash_dropped,
                split_q,
                &forced,
                collected,
                eff_ranks,
                showdown_ctx,
                &mut chosen,
                &check_nested_ok,
            ) {
                return Ok((true, resolve_net_for_chosen(&chosen)));
            }
            return Err(1);
        }
    }

    if eq_classes.len() > 10 {
        return Err(1);
    }

    let mut cands_unsplit: [Vec<u32>; MAX_EXACT_LAYERS] = Default::default();
    let mut cands_all: [Vec<u32>; MAX_EXACT_LAYERS] = Default::default();
    let mut elig_cls = [0u32; MAX_EXACT_LAYERS];
    for r in 0..n_layers {
        for (ci, &(sig, _)) in eq_classes.iter().enumerate() {
            if (sig & (1u32 << r)) != 0 {
                elig_cls[r] |= 1u32 << ci;
            }
        }
    }
    for r in 0..n_layers {
        if eff_g[r] == 0 && elig_w[r] == 0 {
            cands_unsplit[r].push(0);
            cands_all[r].push(0);
            continue;
        }
        let ec = elig_cls[r];
        let fc = forced[r];
        let mut csub = ec;
        while csub > 0 {
            let mut sub = 0u32;
            let mut cm = csub;
            while cm != 0 {
                let ci = cm.trailing_zeros() as usize;
                cm &= cm - 1;
                sub |= eq_classes[ci].1;
            }
            if (sub & fc) == fc {
                let cnt = sub.count_ones();
                let rank_ok = if let Some(ranks) = eff_ranks {
                    if let Some(win_rk) = resolve_tie_group_rank(sub, ranks, showdown_ctx) {
                        layer_winners_beat_losers_with_ranks(
                            layers[r].eligible_mask,
                            sub,
                            win_rk,
                            ranks,
                            showdown_ctx,
                        )
                    } else {
                        false
                    }
                } else {
                    true
                };
                if rank_ok {
                    cands_all[r].push(sub);
                    if cnt == 1 {
                        cands_unsplit[r].push(sub);
                    }
                }
            }
            csub = (csub - 1) & ec;
        }
        if cands_all[r].is_empty() {
            return Err(1);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_feasible(
        r: usize,
        n_layers: usize,
        union_mask: u32,
        w_mask: u32,
        elig_union_suffix: &[u32; MAX_EXACT_LAYERS + 1],
        elig_w: &[u32; MAX_EXACT_LAYERS],
        layers: &[ExactPotLayer],
        eff_g: &[i128; MAX_EXACT_LAYERS],
        fees_nn: i128,
        splash_dropped: Units,
        split_q: i128,
        collected: &[Units],
        cur_lo: &mut [i128; 32],
        cur_hi: &mut [i128; 32],
        cands: &[Vec<u32>; MAX_EXACT_LAYERS],
        chosen: &mut [u32; MAX_EXACT_LAYERS],
        check_fn: &dyn Fn(&[u32; MAX_EXACT_LAYERS]) -> bool,
    ) -> bool {
        if (union_mask | elig_union_suffix[r]) != w_mask {
            return false;
        }
        if r == n_layers {
            return union_mask == w_mask && check_fn(chosen);
        }

        let must_include = (w_mask & !union_mask) & !elig_union_suffix[r + 1];

        // Single-board weak-order forcing: when an earlier superset layer `p < r` already shares
        // a winner inside `elig(r)`, `chosen[r]` is uniquely forced to `chosen[p] & elig(r)`.
        let mut forced_overlap: Option<u32> = None;
        for p in 0..r {
            let wp = chosen[p];
            if wp != 0 && (layers[r].eligible_mask & !layers[p].eligible_mask) == 0 {
                let ov = wp & layers[r].eligible_mask;
                if ov != 0 {
                    if let Some(prev_ov) = forced_overlap {
                        if prev_ov != ov {
                            return false;
                        }
                    } else {
                        forced_overlap = Some(ov);
                    }
                }
            }
        }

        let mut try_branch = |sub: u32| -> bool {
            if (sub & must_include) != must_include {
                return false;
            }
            for p in 0..r {
                let wp = chosen[p];
                if wp != 0 && (layers[r].eligible_mask & !layers[p].eligible_mask) == 0 {
                    let ov = wp & layers[r].eligible_mask;
                    if ov != 0 && sub != ov {
                        return false;
                    }
                }
            }
            let mut future_avail = 0u32;
            for q in (r + 1)..n_layers {
                if (layers[q].eligible_mask & !layers[r].eligible_mask) != 0 {
                    future_avail |= elig_w[q];
                } else {
                    let ov = sub & layers[q].eligible_mask;
                    if ov == 0 {
                        future_avail |= elig_w[q];
                    } else {
                        future_avail |= ov;
                    }
                }
            }
            if (union_mask | sub | future_avail) != w_mask {
                return false;
            }

            let k = sub.count_ones() as i128;
            let (share_lo, share_hi) = if k == 0 {
                (0i128, 0i128)
            } else {
                let min_net_r = (eff_g[r] - fees_nn).max(0);
                let split_tol = if k >= 2 || (r == 0 && splash_dropped > 0) {
                    split_q
                } else {
                    0
                };
                (
                    ((min_net_r / k) - split_tol).max(0),
                    ((eff_g[r] + k - 1) / k) + split_tol,
                )
            };

            let mut applied_mask = 0u32;
            let mut sm = sub;
            let mut bounds_ok = true;
            while sm != 0 {
                let s = sm.trailing_zeros() as usize;
                sm &= sm - 1;
                cur_lo[s] += share_lo;
                cur_hi[s] += share_hi;
                applied_mask |= 1u32 << s;
                let col_s = collected[s] as i128;
                if cur_lo[s] > col_s {
                    bounds_ok = false;
                    break;
                }
                if (elig_union_suffix[r + 1] & (1u32 << s)) == 0 && cur_hi[s] < col_s {
                    bounds_ok = false;
                    break;
                }
            }

            let res = if bounds_ok {
                chosen[r] = sub;
                search_feasible(
                    r + 1,
                    n_layers,
                    union_mask | sub,
                    w_mask,
                    elig_union_suffix,
                    elig_w,
                    layers,
                    eff_g,
                    fees_nn,
                    splash_dropped,
                    split_q,
                    collected,
                    cur_lo,
                    cur_hi,
                    cands,
                    chosen,
                    check_fn,
                )
            } else {
                false
            };

            let mut um = applied_mask;
            while um != 0 {
                let s = um.trailing_zeros() as usize;
                um &= um - 1;
                cur_lo[s] -= share_lo;
                cur_hi[s] -= share_hi;
            }
            res
        };

        if let Some(forced_sub) = forced_overlap {
            if !cands[r].contains(&forced_sub) {
                return false;
            }
            return try_branch(forced_sub);
        }

        for &sub in &cands[r] {
            if try_branch(sub) {
                return true;
            }
        }
        false
    }

    let mut elig_suffix = [0u32; MAX_EXACT_LAYERS + 1];
    for r in (0..n_layers).rev() {
        elig_suffix[r] = elig_suffix[r + 1] | elig_w[r];
    }

    let resolve_net_for_chosen = |chosen_arr: &[u32; MAX_EXACT_LAYERS]| -> Option<Vec<Units>> {
        let pnet = partial_net_layers?;
        resolve_feasible_partial_net_layers(
            n_layers,
            &eff_g[..n_layers],
            fees_nn,
            splash_bonus as i128,
            splash_dropped,
            &pnet[..n_layers],
            chosen_arr,
            &w_seats,
            collected,
            &explicit,
            chip_tolerance,
            is_chip_currency,
        )
    };

    let hidden_by_rank_cache: std::sync::OnceLock<Vec<(u32, Vec<(u8, u8)>)>> =
        std::sync::OnceLock::new();
    let mut chosen = [0u32; MAX_EXACT_LAYERS];
    let mut cur_lo = [0i128; 32];
    let mut cur_hi = [0i128; 32];
    let check_search_ok = |subsets: &[u32; MAX_EXACT_LAYERS]| -> bool {
        check_subsets(subsets)
            && verify_global_showdown_card_assignment(
                n_layers,
                layers,
                subsets,
                eff_ranks,
                showdown_ctx,
                &hidden_by_rank_cache,
            )
            && (partial_net_layers.is_none() || resolve_net_for_chosen(subsets).is_some())
    };
    if search_feasible(
        0,
        n_layers,
        0,
        w_mask,
        &elig_suffix,
        &elig_w,
        layers,
        &eff_g,
        fees_nn,
        splash_dropped,
        split_q,
        collected,
        &mut cur_lo,
        &mut cur_hi,
        &cands_unsplit,
        &mut chosen,
        &check_search_ok,
    ) {
        return Ok((false, resolve_net_for_chosen(&chosen)));
    }
    cur_lo.fill(0);
    cur_hi.fill(0);
    if search_feasible(
        0,
        n_layers,
        0,
        w_mask,
        &elig_suffix,
        &elig_w,
        layers,
        &eff_g,
        fees_nn,
        splash_dropped,
        split_q,
        collected,
        &mut cur_lo,
        &mut cur_hi,
        &cands_all,
        &mut chosen,
        &check_search_ok,
    ) {
        return Ok((true, resolve_net_for_chosen(&chosen)));
    }

    Err(1)
}

/// Narrow allowance for WPN MTT 3+way single-pot splits where WPN awards all `(pot % k)` odd
/// chips to a single tied winner (`pot = 137600 -> 45866 / 45866 / 45868`), preserving exact
/// conservation, eligibility, explicit layer bounds, and NLH showdown rank equality.
pub fn is_wpn_single_pot_full_rem_split(
    layer: &ExactPotLayer,
    collected_total: &[Units],
    explicit_seat_layer: &[(usize, usize, Units)],
    winners_count: usize,
    nlh_ranks: Option<&[Option<u32>]>,
) -> bool {
    let gross = layer.gross_units;
    if gross <= 0 || winners_count < 3 {
        return false;
    }
    let mut sum: i128 = 0;
    let mut win_mask: u32 = 0;
    let mut actual_winners: usize = 0;
    for (s, &c) in collected_total.iter().enumerate() {
        if c < 0 {
            return false;
        }
        if c > 0 {
            if s >= 32 || (layer.eligible_mask & (1u32 << s)) == 0 {
                return false;
            }
            win_mask |= 1u32 << s;
            actual_winners += 1;
            sum += c as i128;
        }
    }
    if actual_winners != winners_count || sum != gross as i128 {
        return false;
    }
    if !explicit_seat_layer.is_empty() {
        let mut exp_sum = vec![0i128; collected_total.len()];
        for &(s, r, amt) in explicit_seat_layer {
            if r != 0 || amt < 0 {
                return false;
            }
            let Some(slot) = exp_sum.get_mut(s) else {
                return false;
            };
            *slot += amt as i128;
        }
        for (s, &es) in exp_sum.iter().enumerate() {
            if es > 0 && es != collected_total[s] as i128 {
                return false;
            }
        }
    }
    if let Some(ranks) = nlh_ranks {
        let mut w_rk: Option<u32> = None;
        for (s, &c) in collected_total.iter().enumerate() {
            if c > 0 {
                if let Some(rk) = ranks.get(s).copied().flatten() {
                    if let Some(prev) = w_rk {
                        if rk != prev {
                            return false;
                        }
                    } else {
                        w_rk = Some(rk);
                    }
                }
            }
        }
        if let Some(best_rk) = w_rk {
            let mut losers = layer.eligible_mask & !win_mask;
            while losers != 0 {
                let s = losers.trailing_zeros() as usize;
                losers &= losers - 1;
                if let Some(lrk) = ranks.get(s).copied().flatten() {
                    if lrk >= best_rk {
                        return false;
                    }
                }
            }
        }
    }
    let q: i128 = if gross % 10_000 == 0
        && collected_total.iter().all(|&c| c == 0 || c % 10_000 == 0)
    {
        10_000
    } else if gross % 100 == 0 && collected_total.iter().all(|&c| c == 0 || c % 100 == 0) {
        100
    } else {
        1
    };
    let k = winners_count as i128;
    let total_q = (gross as i128) / q;
    let base = (total_q / k) * q;
    let rem = (total_q % k) * q;
    if rem <= 0 {
        return false;
    }
    let mut base_cnt = 0usize;
    let mut rem_cnt = 0usize;
    for &c in collected_total {
        if c <= 0 {
            continue;
        }
        let ci = c as i128;
        if ci == base {
            base_cnt += 1;
        } else if ci == base + rem {
            rem_cnt += 1;
        } else {
            return false;
        }
    }
    base_cnt == winners_count - 1 && rem_cnt == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r9_b3_mixed_bad_partial_label_rejected_both_orders() {
        // QQ ($100.01) vs AA ($200) + AA ($200) -> Main=$300.03 (lo=$150.01, hi=$150.02, rem=1), Side=$199.98 (lo=hi=$99.99)
        let layers = [
            ExactPotLayer { gross_units: 3_000_300, eligible_mask: 0b011 },
            ExactPotLayer { gross_units: 1_999_800, eligible_mask: 0b011 },
        ];
        // Both seat orderings: seat 0 = DeepA / seat 1 = DeepB AND seat 0 = DeepB / seat 1 = DeepA
        for (sa, sb) in [(0usize, 1usize), (1usize, 0usize)] {
            let mut collected = [0i64; 3];
            collected[sa] = 2_500_000; // $150.02 [Main] + $99.98 [untagged] = $250.00 (w_need=0, yet Main=$150.02 claimed the odd cent!)
            collected[sb] = 2_500_100; // $250.01 [untagged]
            let explicit = [(sa, 0usize, 1_500_200)];
            assert!(
                check_joint_payout_feasibility(&layers, &collected, &explicit, 0, 0, 100, None, None).is_err(),
                "impossible partial-labeled split (sa={sa}, sb={sb}) must fail"
            );
        }
    }

    #[test]
    fn r9_b3_mixed_symmetric_bad_partial_label_rejected() {
        let layers = [
            ExactPotLayer { gross_units: 3_000_300, eligible_mask: 0b011 },
            ExactPotLayer { gross_units: 1_999_800, eligible_mask: 0b011 },
        ];
        // DeepA claims $150.01 [Main] (lo[0]) + $100.00 [untagged] = $250.01 -> impossible because Side=$199.98 has rem=0!
        for (sa, sb) in [(0usize, 1usize), (1usize, 0usize)] {
            let mut collected = [0i64; 3];
            collected[sa] = 2_500_100;
            collected[sb] = 2_500_000;
            let explicit = [(sa, 0usize, 1_500_100)];
            assert!(
                check_joint_payout_feasibility(&layers, &collected, &explicit, 0, 0, 100, None, None).is_err(),
                "symmetric impossible partial-labeled split (sa={sa}, sb={sb}) must fail"
            );
        }
    }

    #[test]
    fn r9_b3_mixed_valid_partial_label_accepted_both_orders() {
        let layers = [
            ExactPotLayer { gross_units: 3_000_300, eligible_mask: 0b011 },
            ExactPotLayer { gross_units: 1_999_800, eligible_mask: 0b011 },
        ];
        // Valid: DeepA $150.02 [Main] + $99.99 [untagged] = $250.01, DeepB $250.00 [untagged]
        for (sa, sb) in [(0usize, 1usize), (1usize, 0usize)] {
            let mut collected = [0i64; 3];
            collected[sa] = 2_500_100;
            collected[sb] = 2_500_000;
            let explicit = [(sa, 0usize, 1_500_200)];
            let res = check_joint_payout_feasibility(&layers, &collected, &explicit, 0, 0, 100, None, None);
            assert_eq!(res, Ok(true), "valid partial-labeled split (sa={sa}, sb={sb}) must pass");
        }
    }

    #[test]
    fn r10_b3_and_r9_b3_summary_pot_line_and_fees_strictness() {
        let neg_rake = parse_summary_pot_line_strict("Total pot $20.00 | Rake -$1.00 | Splash fee $1.00");
        assert!(neg_rake.first_error().is_some(), "negative Rake must set fee_error");
        assert_eq!(neg_rake.rake, -10_000, "out.rake stays signed for CoinPoker post-recovery");

        for bad_line in [
            "Total pot $20.00 | Rake $1.00 | Splash fee -$1.00",
            "Total pot $20.00 | Rake $1.00 | Splash fee $-1.00",
            "Total pot $20.00 | Rake $0 | Jackpot -$0.50",
            "Total pot -$20.00 | Rake $0",
            "Total pot $20.00 Main pot -$20.00 | Rake $0",
            "Total pot $20.00 Main pot $10.00 Side pot -$10.00 | Rake $0",
            "Total pot ??? | Rake $0",
            "Total pot $20.00 | Rake ???",
            "Total pot $20.00 | Rake $0 Side pot-0 $1",
            "Total pot $20.00 | Total pot $20.00 | Rake $0",
            "Total pot $20.00 | Rake $0 Total pot $20.00",
            "Total pot $20.00 | Main pot $20.00 Total pot $20.00 | Rake $0",
            "Total pot $20.00 | Side pot 1 $5.00 Total pot $20.00 | Rake $0",
            "Total pot $20.00 | Extra Total pot $20.00 | Rake $0",
        ] {
            let parsed = parse_summary_pot_line_strict(bad_line);
            assert!(parsed.first_error().is_some(), "must reject summary line: {bad_line}");
        }

        let good_line = parse_summary_pot_line_strict("Total pot $20.00 | Rake $1.00 | Jackpot $0.50");
        assert_eq!(good_line.first_error(), None);
        assert_eq!(good_line.total_pot, Some(Ok(200_000)));
        assert_eq!(good_line.rake, 10_000);
        assert_eq!(good_line.jackpot, 5_000);

        let two_line_dup = "*** SUMMARY ***\nTotal pot $20.00 | Rake $1.00\nTotal pot $20.00 | Rake $1.00\n";
        let dup_res = parse_declared_pots_from_raw_text(two_line_dup).unwrap();
        assert!(dup_res.first_error().is_some(), "two-line Total pot in SUMMARY must fail");

        let single_ok = parse_declared_pots_from_raw_text("*** SUMMARY ***\nTotal pot $20.00 | Rake $1.00\n").unwrap();
        assert_eq!(single_ok.first_error(), None);
    }

    #[test]
    fn astra_r1_p1_6_and_new_p1_04_multi_layer_raked_laminar_and_stress() {
        // R1 P1 #6: 3-layer raked laminar `[40, 30, 20]`, fees = 3, chip_tolerance = 0:
        // Valid 3-layer split `collected = [38, 29, 20]` (total=87, net from layers: 38/29/20) -> Ok;
        // Impossible overclaim in Main `collected = [41, 26, 20]` -> Err;
        // Total < total_net `collected = [37, 27, 20]` -> Err.
        let layers = [
            ExactPotLayer { gross_units: 40, eligible_mask: 0b111 },
            ExactPotLayer { gross_units: 30, eligible_mask: 0b110 },
            ExactPotLayer { gross_units: 20, eligible_mask: 0b100 },
        ];
        assert!(
            check_joint_payout_feasibility(&layers, &[38, 29, 20], &[], 3, 0, 0, None, None).is_ok(),
            "3-layer raked [38, 29, 20] must pass"
        );
        assert!(
            check_joint_payout_feasibility(&layers, &[41, 26, 20], &[], 3, 0, 0, None, None).is_err(),
            "3-layer raked overclaiming layer 0 ([41, 26, 20]) must fail"
        );
        assert!(
            check_joint_payout_feasibility(&layers, &[37, 27, 20], &[], 3, 0, 0, None, None).is_err(),
            "3-layer raked short total ([37, 27, 20]) must fail"
        );

        // Nested split + side raked (`eligible_mask`: layer 0 split 0b011, layer 1 0b110, layer 2 0b100).
        // If seat 0+1 split Main (`40` minus `<=3` fees -> seat 0 gets 19, seat 1 gets 19 + Side1 `29` = 48): `[19, 48, 20]` Ok;
        // If seat 0 claims `22` (`> 40/2`), `[22, 45, 20]` must fail.
        let nested_layers = [
            ExactPotLayer { gross_units: 40, eligible_mask: 0b011 },
            ExactPotLayer { gross_units: 30, eligible_mask: 0b110 },
            ExactPotLayer { gross_units: 20, eligible_mask: 0b100 },
        ];
        assert!(
            check_joint_payout_feasibility(&nested_layers, &[19, 48, 20], &[], 3, 0, 0, None, None).is_ok(),
            "nested split+side raked [19, 48, 20] must pass"
        );
        assert!(
            check_joint_payout_feasibility(&nested_layers, &[22, 45, 20], &[], 3, 0, 0, None, None).is_err(),
            "nested split+side raked overclaim [22, 45, 20] must fail"
        );

        // NEW-P1-04: 8-layer 9-player infeasible stress must prune rapidly (< 50 ms).
        let stress_layers = [
            ExactPotLayer { gross_units: 90, eligible_mask: 0x1FF },
            ExactPotLayer { gross_units: 80, eligible_mask: 0x1FE },
            ExactPotLayer { gross_units: 70, eligible_mask: 0x1FC },
            ExactPotLayer { gross_units: 60, eligible_mask: 0x1F8 },
            ExactPotLayer { gross_units: 50, eligible_mask: 0x1F0 },
            ExactPotLayer { gross_units: 40, eligible_mask: 0x1E0 },
            ExactPotLayer { gross_units: 30, eligible_mask: 0x1C0 },
            ExactPotLayer { gross_units: 20, eligible_mask: 0x180 },
        ];
        let stress_collected = [12, 18, 30, 40, 50, 60, 70, 80, 80];
        let t0 = std::time::Instant::now();
        let stress_res =
            check_joint_payout_feasibility(&stress_layers, &stress_collected, &[], 0, 0, 0, None, None);
        let elapsed = t0.elapsed();
        assert!(stress_res.is_err(), "8-layer infeasible stress must fail");
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "8-layer stress must prune in <50ms, took {elapsed:?}"
        );
    }

    #[test]
    fn r4_p1_08_multi_layer_raked_split_three_odd_cents_and_bad_explicit() {
        // Astra R3 P1-08: 4 players $1/$2/$3/$3 -> layers [$4, $3, $2], fees $0.03, chip_tol $0.01.
        // C & D tie all 3 layers: Main=2.00/1.99, Side1=1.50/1.49, Side2=1.00/0.99 => C=4.50, D=4.47.
        let layers3 = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b1111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b1110 },
            ExactPotLayer { gross_units: 20_000, eligible_mask: 0b1100 },
        ];
        let valid_col = [0, 0, 45_000, 44_700];
        let valid_explicit = [
            (2, 0, 20_000),
            (3, 0, 19_900),
            (2, 1, 15_000),
            (3, 1, 14_900),
            (2, 2, 10_000),
            (3, 2, 9_900),
        ];
        assert_eq!(
            check_joint_payout_feasibility(&layers3, &valid_col, &valid_explicit, 300, 0, 100, None, None),
            Ok(true),
            "3-layer raked split 2.00/1.99 + 1.50/1.49 + 1.00/0.99 must pass"
        );
        assert_eq!(
            check_joint_payout_feasibility(&layers3, &valid_col, &[], 300, 0, 100, None, None),
            Ok(true),
            "untagged 3-layer raked split C=4.50 D=4.47 must pass"
        );

        let bad_col = [0, 0, 44_900, 44_800];
        let bad_explicit = [
            (2, 0, 20_100),
            (3, 0, 19_800),
            (2, 1, 14_900),
            (3, 1, 15_000),
            (2, 2, 9_900),
            (3, 2, 10_000),
        ];
        assert!(
            check_joint_payout_feasibility(&layers3, &bad_col, &bad_explicit, 300, 0, 100, None, None).is_err(),
            "impossible Main=2.01/1.98 spread > $0.01 must fail"
        );
        assert!(
            check_joint_payout_feasibility(&layers3, &[0, 0, 45_100, 44_600], &[], 300, 0, 100, None, None).is_err(),
            "impossible untagged 3-layer diff $0.05 > $0.03 must fail"
        );

        // Also check 2-layer raked interval path rejects Main=2.01/1.98, Side1=1.49/1.50.
        let layers2 = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b110 },
        ];
        let bad_col2 = [0, 35_000, 34_800];
        let bad_explicit2 = [
            (1, 0, 20_100),
            (2, 0, 19_800),
            (1, 1, 14_900),
            (2, 1, 15_000),
        ];
        assert!(
            check_joint_payout_feasibility(&layers2, &bad_col2, &bad_explicit2, 200, 0, 100, None, None).is_err(),
            "2-layer raked Main=2.01/1.98 must fail"
        );
        let valid_col2 = [0, 35_000, 34_800];
        let valid_explicit2 = [
            (1, 0, 20_000),
            (2, 0, 19_900),
            (1, 1, 15_000),
            (2, 1, 14_900),
        ];
        assert_eq!(
            check_joint_payout_feasibility(&layers2, &valid_col2, &valid_explicit2, 200, 0, 100, None, None),
            Ok(true),
            "2-layer raked Main=2.00/1.99 Side1=1.50/1.49 must pass"
        );
    }

    #[test]
    fn r4_p1_09_tournament_low_blinds_odd_chip_split() {
        // Astra R3 P1-09: 15/30 tournament blinds -> chip_tolerance=3000 (< 1 chip = 10_000),
        // pot 625 split 312 + 313 must pass, while 311 + 314 must fail.
        let layers = [ExactPotLayer {
            gross_units: 6_250_000,
            eligible_mask: 0b11,
        }];
        assert_eq!(
            check_joint_payout_feasibility_with_currency(
                &layers,
                &[3_120_000, 3_130_000],
                &[],
                0,
                0,
                3_000,
                true,
                None,
                None,
            ),
            Ok(true),
            "15/30 tournament odd-chip split 312+313 must pass"
        );
        assert!(
            check_joint_payout_feasibility_with_currency(
                &layers,
                &[3_110_000, 3_140_000],
                &[],
                0,
                0,
                3_000,
                true,
                None,
                None,
            )
            .is_err(),
            "15/30 tournament invalid split 311+314 must fail"
        );
    }

    #[test]
    fn r5_p1_08_untagged_rake_parity_caps_and_two_layer() {
        // Astra R4 P1-08: 4 players $1/$2/$3/$3 -> gross layers $4/$3/$2, rake $0.01 (100 units),
        // C & D tie all three layers, NO explicit tags: C=$4.51/D=$4.48 must fail while $4.50/$4.49 passes.
        let layers3 = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b1111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b1110 },
            ExactPotLayer { gross_units: 20_000, eligible_mask: 0b1100 },
        ];
        assert!(
            check_joint_payout_feasibility(&layers3, &[0, 0, 45_100, 44_800], &[], 100, 0, 100, None, None)
                .is_err(),
            "untagged $4/$3/$2 with $0.01 rake cannot produce $4.51/$4.48"
        );
        assert_eq!(
            check_joint_payout_feasibility(&layers3, &[0, 0, 45_000, 44_900], &[], 100, 0, 100, None, None),
            Ok(true),
            "untagged $4/$3/$2 with $0.01 rake must accept $4.50/$4.49"
        );

        // With $0.02 rake (200 units), $4.50/$4.48 (diff 200) is possible while $4.51/$4.47 (diff 400) fails.
        assert_eq!(
            check_joint_payout_feasibility(&layers3, &[0, 0, 45_000, 44_800], &[], 200, 0, 100, None, None),
            Ok(true),
            "untagged $4/$3/$2 with $0.02 rake must accept $4.50/$4.48"
        );
        assert!(
            check_joint_payout_feasibility(&layers3, &[0, 0, 45_100, 44_700], &[], 200, 0, 100, None, None)
                .is_err(),
            "untagged $4/$3/$2 with $0.02 rake cannot produce $4.51/$4.47"
        );

        // Two-layer $4/$3 with 0 rake: both gross pots even-divisible by 2*$0.01 -> only $3.50/$3.50 is valid.
        let layers2 = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b110 },
        ];
        assert_eq!(
            check_joint_payout_feasibility(&layers2, &[0, 35_000, 35_000], &[], 0, 0, 100, None, None),
            Ok(true),
            "2-layer unraked $4/$3 must accept $3.50/$3.50"
        );
        assert!(
            check_joint_payout_feasibility(&layers2, &[0, 35_100, 34_900], &[], 0, 0, 100, None, None)
                .is_err(),
            "2-layer unraked $4/$3 cannot produce $3.51/$3.49"
        );

        // 3-way $3/$3/$3 with $0.01 rake: at most 1 layer odd -> diff max $0.01 ($3.00/$3.00/$2.99 ok, $3.01/$2.99/$2.99 err).
        let layers3w = [
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b111 },
        ];
        assert_eq!(
            check_joint_payout_feasibility(&layers3w, &[30_000, 30_000, 29_900], &[], 100, 0, 100, None, None),
            Ok(true),
            "3-way $3/$3/$3 with $0.01 rake must accept $3.00/$3.00/$2.99"
        );
        assert!(
            check_joint_payout_feasibility(&layers3w, &[30_100, 29_900, 29_900], &[], 100, 0, 100, None, None)
                .is_err(),
            "3-way $3/$3/$3 with $0.01 rake cannot produce $3.01/$2.99/$2.99"
        );
    }

    #[test]
    fn r6_p1_01_discrete_raked_laminar_counterexamples_and_controls() {
        // 1. Astra R5 2-layer 1/2/2/2 ($4/$3 gross, $0.01 rake, winners ABCD / BCD):
        //    $0.99 / $2.01 / $1.99 / $2.00 is impossible (0/7 allocations), while $0.99 / $2.00 / $2.00 / $2.00 passes.
        let r5_layers2 = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b1111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b1110 },
        ];
        assert!(
            check_joint_payout_feasibility(
                &r5_layers2,
                &[9_900, 20_100, 19_900, 20_000],
                &[],
                100,
                0,
                100,
                None,
                None,
            )
            .is_err(),
            "R5-P1-01 2-layer impossible 0.99/2.01/1.99/2.00 must fail"
        );
        assert_eq!(
            check_joint_payout_feasibility(
                &r5_layers2,
                &[9_900, 20_000, 20_000, 20_000],
                &[],
                100,
                0,
                100,
                None,
                None,
            ),
            Ok(true),
            "R5-P1-01 2-layer positive control 0.99/2.00/2.00/2.00 must pass"
        );

        // 2. Astra R5 3-layer 1/1.50/2.50/2.50/2.50 ($5/$2/$3 gross, $0.01 rake, winners CDE / CDE / CDE):
        //    0/0/3.35/3.32/3.32 is impossible (0/45 allocations), while 0/0/3.33/3.33/3.33 and feasible odd splits pass.
        let r5_layers3 = [
            ExactPotLayer { gross_units: 50_000, eligible_mask: 0b11111 },
            ExactPotLayer { gross_units: 20_000, eligible_mask: 0b11110 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b11100 },
        ];
        assert!(
            check_joint_payout_feasibility(
                &r5_layers3,
                &[0, 0, 33_500, 33_200, 33_200],
                &[],
                100,
                0,
                100,
                None,
                None,
            )
            .is_err(),
            "R5-P1-01 3-layer impossible 0/0/3.35/3.32/3.32 must fail"
        );
        for ok_col in [
            [0, 0, 33_300, 33_300, 33_300],
            [0, 0, 33_400, 33_300, 33_200],
            [0, 0, 33_400, 33_400, 33_100],
        ] {
            assert_eq!(
                check_joint_payout_feasibility(&r5_layers3, &ok_col, &[], 100, 0, 100, None, None),
                Ok(true),
                "R5-P1-01 3-layer positive control {ok_col:?} must pass"
            );
        }

        // 3. $4.01/$3.00 with $0.03 rake (ceil(401/4)+ceil(300/3) = 101+100 = 201, yet joint odd parity rejects [99, 198, 201, 200]?
        //    Wait: check net sums 99+198+201+200 = 698 = 701 - 3: N0=399 -> (100,100,100,99) or (101,100,99,99),
        //    so B would need 99 from Main and 99 from Side -> N1=299 -> (100,100,99); C gets 101+100=201 is possible if Main=401-2=399?
        //    No, wait: Main max 401 -> 399 gives (100,100,100,99), Side=299 gives (100,100,99) => C=200, D=200, B=199 -> so max_C=200, unless N0=401 (rake=0 on Main, Side=297 => (99,99,99)): 101+99=200!)
        //    So [99, 198, 201, 200] is IMPOSSIBLE even when individual ceils sum to 201!
        let layers_401_300 = [
            ExactPotLayer { gross_units: 40_100, eligible_mask: 0b1111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b1110 },
        ];
        assert!(
            check_joint_payout_feasibility(
                &layers_401_300,
                &[9_900, 19_800, 20_100, 20_000],
                &[],
                300,
                0,
                100,
                None,
                None,
            )
            .is_err(),
            "coupled 401/300 rake 3 impossible [99, 198, 201, 200] must fail"
        );

        // 4. 1-layer 400 gross, rake 4, k=4: [100, 99, 99, 98] cannot come from integer split of 396 (only [99,99,99,99] does).
        let layer1_400 = [ExactPotLayer {
            gross_units: 40_000,
            eligible_mask: 0b1111,
        }];
        assert!(
            check_joint_payout_feasibility(
                &layer1_400,
                &[10_000, 9_900, 9_900, 9_800],
                &[],
                400,
                0,
                100,
                None,
                None,
            )
            .is_err(),
            "1-layer 400 rake 4 [100, 99, 99, 98] must fail"
        );
        assert_eq!(
            check_joint_payout_feasibility(
                &layer1_400,
                &[9_900, 9_900, 9_900, 9_900],
                &[],
                400,
                0,
                100,
                None,
                None,
            ),
            Ok(true),
            "1-layer 400 rake 4 [99, 99, 99, 99] must pass"
        );
    }

    #[test]
    fn r7_p1_01_02_03_04_eight_layer_splash_eleven_winners_and_declared_net() {
        // R6-P1-01: 8-layer 9-way tie with rake 113 cents (100..800, 800 contributions; gross layers 900,800,...,200).
        // 782/782 requires base >= 774 while layer-7 base is at most 673 -> IMPOSSIBLE (budget must NOT exhaust or admit fallback).
        let layers8 = [
            ExactPotLayer { gross_units: 90_000, eligible_mask: 0b1_1111_1111 },
            ExactPotLayer { gross_units: 80_000, eligible_mask: 0b1_1111_1110 },
            ExactPotLayer { gross_units: 70_000, eligible_mask: 0b1_1111_1100 },
            ExactPotLayer { gross_units: 60_000, eligible_mask: 0b1_1111_1000 },
            ExactPotLayer { gross_units: 50_000, eligible_mask: 0b1_1111_0000 },
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b1_1110_0000 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b1_1100_0000 },
            ExactPotLayer { gross_units: 20_000, eligible_mask: 0b1_1000_0000 },
        ];
        let ranks9 = [Some(500u32); 9];
        let t0 = std::time::Instant::now();
        assert!(
            check_joint_payout_feasibility(
                &layers8,
                &[10_000, 19_800, 29_500, 39_100, 48_600, 58_000, 67_300, 78_200, 78_200],
                &[],
                11_300,
                0,
                100,
                None,
                Some(&ranks9),
            )
            .is_err(),
            "R6-P1-01 8-layer raked 782/782 impossible payout must be rejected"
        );
        assert_eq!(
            check_joint_payout_feasibility(
                &layers8,
                &[10_000, 19_800, 29_500, 39_100, 48_600, 58_000, 67_900, 77_900, 77_900],
                &[],
                11_300,
                0,
                100,
                None,
                Some(&ranks9),
            ),
            Ok(true),
            "R6-P1-01 8-layer raked 679/779/779 legal control must pass"
        );
        // Wide-branching raked 8-layer case (large gross + moderate rake so many upgradable layers coexist)
        let layers8_wide = [
            ExactPotLayer { gross_units: 180_000, eligible_mask: 0b1_1111_1111 },
            ExactPotLayer { gross_units: 160_000, eligible_mask: 0b1_1111_1110 },
            ExactPotLayer { gross_units: 140_000, eligible_mask: 0b1_1111_1100 },
            ExactPotLayer { gross_units: 120_000, eligible_mask: 0b1_1111_1000 },
            ExactPotLayer { gross_units: 100_000, eligible_mask: 0b1_1111_0000 },
            ExactPotLayer { gross_units: 80_000, eligible_mask: 0b1_1110_0000 },
            ExactPotLayer { gross_units: 60_000, eligible_mask: 0b1_1100_0000 },
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b1_1000_0000 },
        ];
        // Valid 8-layer raked split summing to 860,000 (880,000 gross - 20,000 rake)
        assert_eq!(
            check_joint_payout_feasibility(
                &layers8_wide,
                &[19_500, 39_000, 58_500, 78_000, 97_600, 117_200, 136_800, 156_600, 156_800],
                &[],
                20_000,
                0,
                100,
                None,
                Some(&ranks9),
            ),
            Ok(true),
            "R6-P1-01 wide raked 8-layer valid control must pass fast"
        );
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(100),
            "R6-P1-01 8-layer exact raked checks took {:?} (>= 100ms)",
            t0.elapsed()
        );

        // R6-P1-02: Splash ceiling & quantum alignment
        let splash_layers_ok = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b0001 },
            ExactPotLayer { gross_units: 30_300, eligible_mask: 0b0110 },
        ];
        assert_eq!(
            check_joint_payout_feasibility_with_currency(
                &splash_layers_ok,
                &[41_900, 15_200, 15_100, 0],
                &[],
                100,
                2_000,
                100,
                false,
                None,
                None,
            ),
            Ok(true),
            "R6-P1-02 legal splash odd-cent payout 419/152/151/0 must pass"
        );
        let splash_layers_bad = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b1111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b1110 },
        ];
        assert!(
            check_joint_payout_feasibility_with_currency(
                &splash_layers_bad,
                &[10_400, 20_600, 20_400, 20_500],
                &[],
                100,
                2_000,
                100,
                false,
                None,
                None,
            )
            .is_err(),
            "R6-P1-02 impossible splash payout 104/206/204/205 must be rejected"
        );

        // R6-P1-03: 11 winners bypass elimination + 12-winner 2-layer test
        let layer11 = [ExactPotLayer {
            gross_units: 110_000,
            eligible_mask: (1u32 << 11) - 1,
        }];
        let mut col11_bad = [9_900 as Units; 11];
        col11_bad[0] = 10_100;
        col11_bad[1] = 9_700;
        assert!(
            check_joint_payout_feasibility(&layer11, &col11_bad, &[], 1_100, 0, 100, None, None)
                .is_err(),
            "R6-P1-03 11-winner impossible payout must be rejected"
        );
        let col11_ok = [9_900 as Units; 11];
        assert_eq!(
            check_joint_payout_feasibility(&layer11, &col11_ok, &[], 1_100, 0, 100, None, None),
            Ok(true),
            "R6-P1-03 11-winner legal split must pass"
        );
        // 12 winners, 2 layers: seat 0 only in main (1190 net of 1200? make 1200/1100, rake 10 -> 100*12 - 12 vs side)
        let layers12 = [
            ExactPotLayer { gross_units: 120_000, eligible_mask: (1u32 << 12) - 1 },
            ExactPotLayer { gross_units: 110_000, eligible_mask: ((1u32 << 12) - 1) & !1u32 },
        ];
        // Rake 1200 total => Main net 11900 (Wait: 12*991+... use 120000->118800 (9900 each), Side 110000->110000 (10000 each))
        let mut col12_ok = [19_900 as Units; 12];
        col12_ok[0] = 9_900;
        assert_eq!(
            check_joint_payout_feasibility(&layers12, &col12_ok, &[], 1_200, 0, 100, None, None),
            Ok(true),
            "R6-P1-03 12-winner 2-layer legal control must pass"
        );
        let mut col12_bad = col12_ok;
        col12_bad[1] += 200;
        col12_bad[2] -= 200;
        assert!(
            check_joint_payout_feasibility(&layers12, &col12_bad, &[], 1_200, 0, 100, None, None)
                .is_err(),
            "R6-P1-03 12-winner 2-layer impossible payout must be rejected"
        );

        // R6-P1-04: Declared net pot breakdown constrains mixed explicit/untagged collections,
        // while declared gross pot breakdown remains non-constraining against exact net split.
        let decl_layers = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b11 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b10 },
        ];
        let decl_net = DeclaredPotBreakdown {
            main_pot: Some(39_500),
            side_pots: &[29_500],
        };
        assert!(
            check_joint_payout_feasibility(
                &decl_layers,
                &[39_000, 30_000],
                &[(0, 0, 39_000)],
                1_000,
                0,
                100,
                Some(decl_net),
                None,
            )
            .is_err(),
            "R6-P1-04 declared net 395/295 must reject A=390 explicit Main + B=300 untagged"
        );
        assert_eq!(
            check_joint_payout_feasibility(
                &decl_layers,
                &[39_500, 29_500],
                &[(0, 0, 39_500)],
                1_000,
                0,
                100,
                Some(decl_net),
                None,
            ),
            Ok(false),
            "R6-P1-04 declared net 395/295 control must pass"
        );
        let decl_gross = DeclaredPotBreakdown {
            main_pot: Some(40_000),
            side_pots: &[30_000],
        };
        assert_eq!(
            check_joint_payout_feasibility(
                &decl_layers,
                &[39_000, 30_000],
                &[(0, 0, 39_000)],
                1_000,
                0,
                100,
                Some(decl_gross),
                None,
            ),
            Ok(false),
            "R6-P1-04 declared gross 400/300 control must remain unconstrained across layers"
        );
    }

    #[test]
    fn r8_p1_01_02_03_fee_free_splash_sixteen_layers_and_declared_pots() {
        // R7-P1-01: Fee-free splash (`fees == 0`, `splash_dropped > 0`) MUST route through exact
        // integer-quantum max-flow rather than loose chip tolerance bypass.
        let layers_2 = [ExactPotLayer {
            gross_units: 40_000,
            eligible_mask: 0b11,
        }];
        let ranks_2 = [Some(500u32), Some(500u32)];
        assert_eq!(
            check_joint_payout_feasibility_with_currency(
                &layers_2,
                &[21_000, 21_000],
                &[],
                0,
                2_000,
                100,
                false,
                None,
                Some(&ranks_2),
            ),
            Ok(true),
            "R7-P1-01 2-way fee-free splash 210/210 control must pass"
        );
        for bad_col in [[21_100, 20_900], [21_100, 20_800]] {
            assert!(
                check_joint_payout_feasibility_with_currency(
                    &layers_2,
                    &bad_col,
                    &[],
                    0,
                    2_000,
                    100,
                    false,
                    None,
                    Some(&ranks_2),
                )
                .is_err(),
                "R7-P1-01 2-way fee-free splash impossible {bad_col:?} must be rejected"
            );
        }

        let layers_3 = [ExactPotLayer {
            gross_units: 60_000,
            eligible_mask: 0b111,
        }];
        let ranks_3 = [Some(500u32); 3];
        assert_eq!(
            check_joint_payout_feasibility_with_currency(
                &layers_3,
                &[21_000, 21_000, 20_900],
                &[],
                0,
                2_900,
                100,
                false,
                None,
                Some(&ranks_3),
            ),
            Ok(true),
            "R7-P1-01 3-way fee-free odd splash 210/210/209 control must pass"
        );
        assert!(
            check_joint_payout_feasibility_with_currency(
                &layers_3,
                &[21_100, 20_900, 20_900],
                &[],
                0,
                2_900,
                100,
                false,
                None,
                Some(&ranks_3),
            )
            .is_err(),
            "R7-P1-01 3-way fee-free splash 211/209/209 must be rejected"
        );

        // R7-P1-02: 10-seat & 11-seat 9-layer exact verification + >16-layer fail closed.
        // 10-seat 9-layer: seats 0..7 put 100..800, seats 8..9 put 900 -> 9 gross layers = [1000, 100*8?]:
        // Better: construct 9 explicit nested layers summing to 180,000 ($1,800) with seats 8..9 tied at rank 500
        // and seats 0..7 ascending rank 100..107 (mucked/losing). Total rake = 200 (2 cents).
        // Net = 179,800 -> [89_900, 89_900] passes, [90_300, 89_500] MUST fail!
        let layers9_10seat: Vec<ExactPotLayer> = (0..9u32)
            .map(|li| ExactPotLayer {
                gross_units: 20_000,
                eligible_mask: ((1u32 << 10) - 1) & !((1u32 << li) - 1),
            })
            .collect();
        let mut ranks10 = vec![Some(100u32); 10];
        for i in 0..8 {
            ranks10[i] = Some(100 + i as u32);
        }
        ranks10[8] = Some(500);
        ranks10[9] = Some(500);
        let mut col10_ok = vec![0i64; 10];
        col10_ok[8] = 89_900;
        col10_ok[9] = 89_900;
        assert_eq!(
            check_joint_payout_feasibility(
                &layers9_10seat,
                &col10_ok,
                &[],
                200,
                0,
                100,
                None,
                Some(&ranks10),
            ),
            Ok(true),
            "R7-P1-02 10-seat 9-layer 899/899 control must pass"
        );
        let mut col10_bad = vec![0i64; 10];
        col10_bad[8] = 90_300;
        col10_bad[9] = 89_500;
        assert!(
            check_joint_payout_feasibility(
                &layers9_10seat,
                &col10_bad,
                &[],
                200,
                0,
                100,
                None,
                Some(&ranks10),
            )
            .is_err(),
            "R7-P1-02 10-seat 9-layer 903/895 impossible split must be rejected"
        );

        // 11-seat 9-layer with 3 tied top winners (`2700` gross = 9 * 300, rake `3`):
        // `899/899/899` passes, `903/895/899` MUST fail!
        let layers9_11seat: Vec<ExactPotLayer> = (0..9u32)
            .map(|li| ExactPotLayer {
                gross_units: 30_000,
                eligible_mask: ((1u32 << 11) - 1) & !((1u32 << li) - 1),
            })
            .collect();
        let mut ranks11 = vec![Some(100u32); 11];
        for i in 0..8 {
            ranks11[i] = Some(100 + i as u32);
        }
        ranks11[8] = Some(500);
        ranks11[9] = Some(500);
        ranks11[10] = Some(500);
        let mut col11_tied_ok = vec![0i64; 11];
        col11_tied_ok[8] = 89_900;
        col11_tied_ok[9] = 89_900;
        col11_tied_ok[10] = 89_900;
        assert_eq!(
            check_joint_payout_feasibility(
                &layers9_11seat,
                &col11_tied_ok,
                &[],
                300,
                0,
                100,
                None,
                Some(&ranks11),
            ),
            Ok(true),
            "R7-P1-02 11-seat 9-layer 899/899/899 control must pass"
        );
        let mut col11_tied_bad = vec![0i64; 11];
        col11_tied_bad[8] = 90_300;
        col11_tied_bad[9] = 89_500;
        col11_tied_bad[10] = 89_900;
        assert!(
            check_joint_payout_feasibility(
                &layers9_11seat,
                &col11_tied_bad,
                &[],
                300,
                0,
                100,
                None,
                Some(&ranks11),
            )
            .is_err(),
            "R7-P1-02 11-seat 9-layer 903/895/899 impossible split must be rejected"
        );

        // 17-layer synthetic case (> MAX_EXACT_LAYERS = 16) must fail closed, never bypass.
        let layers17: Vec<ExactPotLayer> = (0..17u32)
            .map(|li| ExactPotLayer {
                gross_units: 10_000,
                eligible_mask: ((1u32 << 18) - 1) & !((1u32 << li) - 1),
            })
            .collect();
        let ranks18 = vec![Some(500u32); 18];
        let mut col18 = vec![0i64; 18];
        col18[17] = 170_000;
        assert!(
            check_joint_payout_feasibility(&layers17, &col18, &[], 0, 0, 100, None, Some(&ranks18))
                .is_err(),
            "R7-P1-02 >16 layers must fail closed instead of admitting unverified payout"
        );

        // R7-P1-03: Declared net layer bounds & invalid declaration classification (`405/285`, `385/305`, `401/289`).
        let decl_gross_layers = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b110 },
        ];
        for (main_bad, side_bad) in [(40_500, 28_500), (38_500, 30_500), (40_100, 28_900)] {
            let side_slice = [side_bad];
            let bd = DeclaredPotBreakdown {
                main_pot: Some(main_bad),
                side_pots: &side_slice,
            };
            assert!(
                matches!(
                    classify_declared_pot_layers(&[40_000i128, 30_000], 1_000, 0, 100, Some(bd)),
                    ClassifiedDeclaredPots::Invalid(_)
                ),
                "R7-P1-03 oversized/invalid declared net {main_bad}/{side_bad} must classify Invalid"
            );
            assert!(
                check_joint_payout_feasibility(
                    &decl_gross_layers,
                    &[39_200, 29_800, 0],
                    &[],
                    1_000,
                    0,
                    100,
                    Some(bd),
                    None,
                )
                .is_err(),
                "R7-P1-03 impossible declared net {main_bad}/{side_bad} must fail joint feasibility"
            );
        }

        let side_ok = [29_800];
        let bd_ok = DeclaredPotBreakdown {
            main_pot: Some(39_200),
            side_pots: &side_ok,
        };
        assert_eq!(
            classify_declared_pot_layers(&[40_000i128, 30_000], 1_000, 0, 100, Some(bd_ok)),
            ClassifiedDeclaredPots::Net(vec![39_200, 29_800])
        );
        assert_eq!(
            check_joint_payout_feasibility(
                &decl_gross_layers,
                &[39_200, 29_800, 0],
                &[],
                1_000,
                0,
                100,
                Some(bd_ok),
                None,
            ),
            Ok(false),
            "R7-P1-03 valid declared net 392/298 with matching 392/298 collects must pass"
        );
            assert!(
                check_joint_payout_feasibility(
                    &decl_gross_layers,
                    &[39_000, 30_000, 0],
                    &[],
                    1_000,
                    0,
                    100,
                    Some(bd_ok),
                    None,
                )
                .is_err(),
                "R7-P1-03 valid declared net 392/298 must reject mismatched 390/300 collects"
            );
    }

    #[test]
    fn r8_p1_domain1_audit_regressions() {
        // R8-P1-01: all 4 rows of the 400/300 rake-10 table + missing-main + PartialNet resolution
        let layers2 = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b110 },
        ];
        // 1) 405/285 rejected; 2) extra layer 405/250/35 rejected; 3) Side 305 missing Main rejected
        for (mp, sides, msg) in [
            (Some(40_500), &[28_500][..], "Main 405 Side 285"),
            (Some(40_500), &[25_000, 3_500][..], "extra side layer 405/250/35"),
            (None, &[30_500][..], "missing Main Side 305"),
        ] {
            let bd = DeclaredPotBreakdown { main_pot: mp, side_pots: sides };
            assert!(
                matches!(
                    classify_declared_pot_layers(&[40_000i128, 30_000], 1_000, 0, 100, Some(bd)),
                    ClassifiedDeclaredPots::Invalid(_)
                ),
                "R8-P1-01 {msg} must classify Invalid"
            );
            assert!(
                check_joint_payout_feasibility(&layers2, &[39_000, 30_000, 0], &[], 1_000, 0, 100, Some(bd), None).is_err(),
                "R8-P1-01 {msg} must fail joint feasibility"
            );
        }
        // 4) Main 390, side absent -> resolves Net([390, 300]), rejects 392/298 collects
        let bd_main_only = DeclaredPotBreakdown { main_pot: Some(39_000), side_pots: &[] };
        assert_eq!(
            classify_declared_pot_layers(&[40_000i128, 30_000], 1_000, 0, 100, Some(bd_main_only)),
            ClassifiedDeclaredPots::Net(vec![39_000, 30_000])
        );
        assert!(
            check_joint_payout_feasibility(&layers2, &[39_200, 29_800, 0], &[], 1_000, 0, 100, Some(bd_main_only), None).is_err(),
            "R8-P1-01 Main 390 side absent must reject 392/298 collects"
        );
        // Reject Main 389 side absent (`rem = 301 > gross_1 = 300`)
        let bd_main_389 = DeclaredPotBreakdown { main_pot: Some(38_900), side_pots: &[] };
        assert!(
            matches!(
                classify_declared_pot_layers(&[40_000i128, 30_000], 1_000, 0, 100, Some(bd_main_389)),
                ClassifiedDeclaredPots::Invalid(_)
            ),
            "R8-P1-01 Main 389 side absent would push side above gross"
        );
        // Valid missing-main Side 295 -> Net([395, 295])
        let bd_side_only = DeclaredPotBreakdown { main_pot: None, side_pots: &[29_500] };
        assert_eq!(
            classify_declared_pot_layers(&[40_000i128, 30_000], 1_000, 0, 100, Some(bd_side_only)),
            ClassifiedDeclaredPots::Net(vec![39_500, 29_500])
        );
        assert_eq!(
            check_joint_payout_feasibility(&layers2, &[39_500, 29_500, 0], &[], 1_000, 0, 100, Some(bd_side_only), None),
            Ok(false)
        );
        assert!(
            check_joint_payout_feasibility(&layers2, &[39_000, 30_000, 0], &[], 1_000, 0, 100, Some(bd_side_only), None).is_err()
        );
        // Valid 3-layer PartialNet
        let bd_partial = DeclaredPotBreakdown { main_pot: Some(39_000), side_pots: &[] };
        let cls_p = classify_declared_pot_layers(&[40_000i128, 30_000, 20_000], 3_000, 0, 100, Some(bd_partial));
        assert_eq!(cls_p, ClassifiedDeclaredPots::PartialNet(vec![Some(39_000), None, None]));
        if let ClassifiedDeclaredPots::PartialNet(part) = cls_p {
            assert_eq!(
                resolve_partial_declared_net_layers(&[40_000i128, 30_000, 20_000], 3_000, 0, &part),
                Some(vec![39_000, 28_800, 19_200])
            );
        }

        // R8-P1-03: single-layer $4.00 pot, $0.10 rake -> $3.88/$3.89/$3.91 rejected, $3.90/$4.00 accepted
        for bad_single in [38_800, 38_900, 39_100] {
            let bd_s = DeclaredPotBreakdown { main_pot: Some(bad_single), side_pots: &[] };
            assert!(
                matches!(
                    classify_declared_pot_layers(&[40_000i128], 1_000, 0, 100, Some(bd_s)),
                    ClassifiedDeclaredPots::Invalid(_)
                ),
                "single-layer {bad_single} off from 39_000 must classify Invalid"
            );
        }
        assert_eq!(
            classify_declared_pot_layers(
                &[40_000i128],
                1_000,
                0,
                100,
                Some(DeclaredPotBreakdown { main_pot: Some(39_000), side_pots: &[] }),
            ),
            ClassifiedDeclaredPots::Net(vec![39_000])
        );
        assert_eq!(
            classify_declared_pot_layers(
                &[40_000i128],
                1_000,
                0,
                100,
                Some(DeclaredPotBreakdown { main_pot: Some(40_000), side_pots: &[] }),
            ),
            ClassifiedDeclaredPots::Gross
        );

        // R8-P1-04: forced board tie with hidden winner (royal flush & rainbow broadway) vs non-forced board
        let make_seat = |seat_no: u8, cards: &str| crate::RawSeat {
            seat_no,
            player_name: format!("S{seat_no}"),
            starting_stack: 20_000,
            bounty: 0,
            hole_cards: crate::HoleCards::parse_tokens(cards),
            is_hero: seat_no == 1,
            is_sitting_out: false,
            showed_hand: !cards.is_empty(),
            mucked_hand: false,
        };
        let make_b = |s: &str| {
            let mut b = crate::BoardSet::EMPTY;
            let cs: Vec<_> = s.split_whitespace().map(|t| crate::Card::parse(t).unwrap()).collect();
            b.set_board(0, &cs);
            b
        };
        let l_rf = [ExactPotLayer { gross_units: 40_000, eligible_mask: 0b11 }];
        for board_s in ["As Ks Qs Js Ts", "As Kd Qc Jh Ts"] {
            let seats = vec![make_seat(1, ""), make_seat(2, "2c 3d")];
            let ctx = compute_nlh_showdown_context(crate::GameType::Nlh, &seats, &make_b(board_s), false).unwrap();
            assert!(
                check_joint_payout_feasibility_with_showdown(
                    &l_rf,
                    &[39_000, 0],
                    &[],
                    1_000,
                    0,
                    100,
                    false,
                    None,
                    Some(&ctx.ranks),
                    Some(&ctx),
                )
                .is_err(),
                "forced tie on {board_s} must reject sole winner"
            );
            assert_eq!(
                check_joint_payout_feasibility_with_showdown(
                    &l_rf,
                    &[19_500, 19_500],
                    &[],
                    1_000,
                    0,
                    100,
                    false,
                    None,
                    Some(&ctx.ranks),
                    Some(&ctx),
                ),
                Ok(true)
            );
        }
        // Non-forced board: hidden seat beats exposed AcKd -> sole winner allowed
        let seats_nf = vec![make_seat(1, ""), make_seat(2, "Ac Kd")];
        let ctx_nf = compute_nlh_showdown_context(crate::GameType::Nlh, &seats_nf, &make_b("2c 7d 9h Js 4s"), false).unwrap();
        assert_eq!(
            check_joint_payout_feasibility_with_showdown(
                &l_rf,
                &[39_000, 0],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&ctx_nf.ranks),
                Some(&ctx_nf),
            ),
            Ok(false)
        );

        // R8-P1-06: d = 0..=100 sweep on $3.90 forced-tie split + valid $1.955/$1.955 sub-cent split
        let seats_tie = vec![make_seat(1, "2c 3d"), make_seat(2, "4h 5c")];
        let ctx_tie = compute_nlh_showdown_context(crate::GameType::Nlh, &seats_tie, &make_b("As Ks Qs Js Ts"), false).unwrap();
        for d in 0..=100i64 {
            let res = check_joint_payout_feasibility_with_showdown(
                &l_rf,
                &[19_500 + d, 19_500 - d],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&ctx_tie.ranks),
                Some(&ctx_tie),
            );
            if d == 0 {
                assert_eq!(res, Ok(true));
            } else {
                assert!(res.is_err(), "R8-P1-06 d={d} fractional offset must reject");
            }
        }
        let l_401 = [ExactPotLayer { gross_units: 40_100, eligible_mask: 0b11 }];
        assert_eq!(
            check_joint_payout_feasibility_with_showdown(
                &l_401,
                &[19_550, 19_550],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&ctx_tie.ranks),
                Some(&ctx_tie),
            ),
            Ok(true),
            "valid $1.955/$1.955 sub-cent equal split must pass"
        );

        // R8-P1-07 & R8-P1-08: fee overflow, duplicate Rake/Splash fee, and HM3 iPoker inline Rake
        let ovf = parse_summary_pot_line_strict(
            "Total pot $4.00 | Rake $922337203685477.5807 | Splash fee $0.0002 | Jackpot $922337203685477.5807",
        );
        assert!(ovf.first_error().as_deref().is_some_and(|e| e.contains("overflow")));
        for dup in [
            "Total pot $4.00 | Rake $2.00 | Rake $0.10",
            "Total pot $4.00 | Rake $0.10 | Splash fee $2.00 | Splash fee $0.00",
            "Total pot $4.00 Rake $2.00 Rake $0.10",
            "Total pot $4.00 Rake $2.00 | Rake $0.10",
        ] {
            let sp = parse_summary_pot_line_strict(dup);
            assert!(sp.first_error().is_some(), "duplicate fee must fail: {dup}");
        }
        let hm3_ipk = parse_summary_pot_line_strict("Total pot €5,456.00 Rake €0.00");
        assert_eq!(hm3_ipk.first_error(), None);
        assert_eq!(hm3_ipk.total_pot, Some(Ok(54_560_000)));
        assert_eq!(hm3_ipk.rake, 0);
    }

    #[test]
    fn r9_domain1_pot_layer_regressions() {
        // R9-P1-02: multi-line summary pot + duplicate Total pot / Rake rejection across lines
        let multi = parse_summary_pot_line_strict(
            "Total pot $10.00\nMain pot $4.00\nSide pot 1 $5.50\nRake $0.50",
        );
        assert_eq!(multi.first_error(), None);
        assert_eq!(multi.total_pot, Some(Ok(100_000)));
        assert_eq!(multi.main_pot, Some(40_000));
        assert_eq!(multi.side_pots, vec![55_000]);
        assert_eq!(multi.rake, 5_000);
        for bad in [
            "Total pot $10.00\nRake $0.50\nTotal pot $10.00",
            "Total pot $10.00\nRake $0.25\nRake $0.25",
            "Total pot $10.00\nJackpot $0.50\nJackpot $0.10",
        ] {
            let sp = parse_summary_pot_line_strict(bad);
            assert!(sp.first_error().is_some(), "multi-line duplicate must fail: {bad}");
        }

        // R9-P1-04: explicit seat-collect floors guide partial net layer resolution
        let layers_p = [
            ExactPotLayer { gross_units: 60_000, eligible_mask: 0b111 },
            ExactPotLayer { gross_units: 140_000, eligible_mask: 0b110 },
        ];
        let raw_partial = "Villain collected $135.00 from side pot\n*** SUMMARY ***\nTotal pot $200.00 | Main pot $55.00 | Rake $10.00\n";
        let seats_p = vec![
            crate::RawSeat {
                seat_no: 1,
                player_name: "Hero".into(),
                starting_stack: 20_000,
                bounty: 0,
                hole_cards: crate::HoleCards::EMPTY,
                is_hero: true,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
            crate::RawSeat {
                seat_no: 2,
                player_name: "Villain".into(),
                starting_stack: 90_000,
                bounty: 0,
                hole_cards: crate::HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
            crate::RawSeat {
                seat_no: 3,
                player_name: "Other".into(),
                starting_stack: 90_000,
                bounty: 0,
                hole_cards: crate::HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
        ];
        let expl = extract_explicit_seat_layers_from_raw_text(&seats_p, raw_partial);
        assert_eq!(expl, vec![(1, 1, 1_350_000)]); // $135.00 = 1_350_000 units
        let resolved = resolve_partial_declared_net_layers_with_explicit(
            &[600_000, 1_400_000],
            100_000,
            0,
            &[Some(550_000), None],
            &expl,
        )
        .expect("partial net resolution with explicit side floor");
        assert_eq!(resolved, vec![550_000, 1_350_000]);
        let _ = layers_p;

        // R9-P1-05: hidden-hand winner check (`2c 3d` on `As Kd Qs Jc 9d` can never strictly beat any 2-card holding)
        let mut board_low = crate::BoardSet::EMPTY;
        board_low.set_board(
            0,
            &["As", "Kd", "Qs", "Jc", "9d"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let hidden_vs_23 = vec![
            crate::RawSeat {
                seat_no: 1,
                player_name: "Hidden".into(),
                starting_stack: 20_000,
                bounty: 0,
                hole_cards: crate::HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
            crate::RawSeat {
                seat_no: 2,
                player_name: "WeakShow".into(),
                starting_stack: 20_000,
                bounty: 0,
                hole_cards: crate::HoleCards::parse_tokens("2c 3d"),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
        ];
        let ctx_low =
            compute_nlh_showdown_context(crate::GameType::Nlh, &hidden_vs_23, &board_low, false)
                .unwrap();
        let single = [ExactPotLayer { gross_units: 40_000, eligible_mask: 0b11 }];
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &single,
                &[0, 39_000],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&ctx_low.ranks),
                Some(&ctx_low),
            )
            .is_err(),
            "exposed 2c 3d cannot sole-win over hidden hand on A-K-Q-J-9"
        );
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &single,
                &[39_000, 0],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&ctx_low.ranks),
                Some(&ctx_low),
            )
            .is_ok(),
            "hidden hand can beat exposed 2c 3d on A-K-Q-J-9"
        );

        // R9-P1-10: strict divisible-split & zero created-money guard in laminar discrete verifier
        let l_even = [ExactPotLayer { gross_units: 40_000, eligible_mask: 0b11 }];
        let tie_seats = vec![
            crate::RawSeat {
                seat_no: 1,
                player_name: "T1".into(),
                starting_stack: 20_000,
                bounty: 0,
                hole_cards: crate::HoleCards::parse_tokens("2h 3h"),
                is_hero: false,
                is_sitting_out: false,
                showed_hand: true,
                mucked_hand: false,
            },
            hidden_vs_23[1].clone(),
        ];
        let tie_ctx =
            compute_nlh_showdown_context(crate::GameType::Nlh, &tie_seats, &board_low, false)
                .unwrap();
        assert_eq!(
            check_joint_payout_feasibility_with_showdown(
                &l_even,
                &[19_500, 19_500],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&tie_ctx.ranks),
                Some(&tie_ctx),
            ),
            Ok(true),
            "exact even raked split must pass"
        );
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &l_even,
                &[19_600, 19_400],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&tie_ctx.ranks),
                Some(&tie_ctx),
            )
            .is_err(),
            "asymmetric $1.96/$1.94 tie split exceeding odd-cent residue must fail"
        );
    }

    #[test]
    fn r10_domain1_pot_layer_regressions() {
        let mk_seat = |seat_no: u8, name: &str, stack: Units, hole: &str| crate::RawSeat {
            seat_no,
            player_name: name.into(),
            starting_stack: stack,
            bounty: 0,
            hole_cards: crate::HoleCards::parse_tokens(hole),
            is_hero: seat_no == 1,
            is_sitting_out: false,
            showed_hand: !hole.is_empty(),
            mucked_hand: false,
        };

        // R10-P1-08: 4-seat $4/$3/$2 gross layers with tied Kc Qc & Kd Qd on side-1 must resolve exact
        // feasible net layers [$3.90, $2.60, $2.00] rather than proportional [$3.90, $2.8162, $1.7838].
        let mut board_p8 = crate::BoardSet::EMPTY;
        board_p8.set_board(
            0,
            &["As", "Ks", "Qh", "8d", "6c"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let seats_p8 = vec![
            mk_seat(1, "P1", 10_000, "Ah Ad"),
            mk_seat(2, "P2", 25_000, "Kc Qc"),
            mk_seat(3, "P3", 45_000, "Kd Qd"),
            mk_seat(4, "P4", 10_000, "7d 4c"),
        ];
        let layers_p8 = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b0111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b0110 },
            ExactPotLayer { gross_units: 20_000, eligible_mask: 0b0100 },
        ];
        let ctx_p8 =
            compute_nlh_showdown_context(crate::GameType::Nlh, &seats_p8, &board_p8, false)
                .unwrap();
        let bd_p8 = DeclaredPotBreakdown {
            main_pot: Some(39_000),
            side_pots: &[],
        };
        let (has_split_p8, net_opt_p8) = check_joint_payout_feasibility_and_resolve_net(
            &layers_p8,
            &[39_000, 13_000, 33_000, 0],
            &[(0, 0, 39_000), (1, 1, 13_000)],
            5_000,
            0,
            100,
            false,
            Some(bd_p8),
            Some(&ctx_p8.ranks),
            Some(&ctx_p8),
        )
        .expect("R10-P1-08 3-layer tied partial net must be feasible");
        assert!(has_split_p8);
        assert_eq!(net_opt_p8, Some(vec![39_000, 26_000, 20_000]));

        // R10-P1-09: exposed single hole card [Tc] on As Kd Qh Jh 9d guarantees Broadway;
        // [9s 3c] cannot solo-win OR tie P2=[Tc], while [4c 5c] passes.
        let mut board_p9 = crate::BoardSet::EMPTY;
        board_p9.set_board(
            0,
            &["As", "Kd", "Qh", "Jh", "9d"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let single_p9 = [ExactPotLayer { gross_units: 40_000, eligible_mask: 0b11 }];
        let seats_tc = vec![
            mk_seat(1, "P1", 20_000, "9s 3c"),
            mk_seat(2, "P2", 20_000, "Tc"),
        ];
        let ctx_tc =
            compute_nlh_showdown_context(crate::GameType::Nlh, &seats_tc, &board_p9, false)
                .unwrap();
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &single_p9,
                &[39_000, 0],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&ctx_tc.ranks),
                Some(&ctx_tc),
            )
            .is_err(),
            "P1=[9s 3c] cannot sole-win over 1-card P2=[Tc] on A-K-Q-J-9"
        );
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &single_p9,
                &[19_500, 19_500],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&ctx_tc.ranks),
                Some(&ctx_tc),
            )
            .is_err(),
            "P1=[9s 3c] cannot tie 1-card P2=[Tc] on A-K-Q-J-9"
        );
        let seats_45 = vec![
            mk_seat(1, "P1", 20_000, "9s 3c"),
            mk_seat(2, "P2", 20_000, "4c 5c"),
        ];
        let ctx_45 =
            compute_nlh_showdown_context(crate::GameType::Nlh, &seats_45, &board_p9, false)
                .unwrap();
        assert_eq!(
            check_joint_payout_feasibility_with_showdown(
                &single_p9,
                &[39_000, 0],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&ctx_45.ranks),
                Some(&ctx_45),
            ),
            Ok(false)
        );

        // R10-P1-10: fully declared divisible multilayer split ($3.98/$2.98/$1.98) rejects missing
        // $0.01 ($0.9800) or $0.0001 ($0.9899), and never allows sub-cent drop on integer-cent layer.
        let mut board_p10 = crate::BoardSet::EMPTY;
        board_p10.set_board(
            0,
            &["2c", "7d", "9h", "Js", "4s"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let seats_p10 = vec![
            mk_seat(1, "P1", 10_000, "5c 6d"),
            mk_seat(2, "P2", 20_000, "5d 6c"),
            mk_seat(3, "P3", 45_000, "As Ks"),
            mk_seat(4, "P4", 45_000, "Ad Kd"),
        ];
        let layers_p10 = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b1111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b1110 },
            ExactPotLayer { gross_units: 20_000, eligible_mask: 0b1100 },
        ];
        let ctx_p10 =
            compute_nlh_showdown_context(crate::GameType::Nlh, &seats_p10, &board_p10, false)
                .unwrap();
        let bd_div = DeclaredPotBreakdown {
            main_pot: Some(39_800),
            side_pots: &[29_800, 19_800],
        };
        assert_eq!(
            check_joint_payout_feasibility_with_showdown(
                &layers_p10,
                &[0, 0, 44_700, 44_700],
                &[],
                600,
                0,
                100,
                false,
                Some(bd_div),
                Some(&ctx_p10.ranks),
                Some(&ctx_p10),
            ),
            Ok(true)
        );
        for bad_col in [[0, 0, 44_600, 44_700], [0, 0, 44_699, 44_700]] {
            assert!(
                check_joint_payout_feasibility_with_showdown(
                    &layers_p10,
                    &bad_col,
                    &[],
                    600,
                    0,
                    100,
                    false,
                    Some(bd_div),
                    Some(&ctx_p10.ranks),
                    Some(&ctx_p10),
                )
                .is_err(),
                "divisible multilayer split with missing money {bad_col:?} must fail"
            );
        }
        // Sub-cent drop clamp test: indivisible $3.9901 (main) + divisible $2.98 + divisible $1.98 (missing $0.0050 -> infeasible)
        let bd_sub = DeclaredPotBreakdown {
            main_pot: Some(39_901),
            side_pots: &[29_800, 19_800],
        };
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &layers_p10,
                &[0, 0, 44_700, 44_751],
                &[],
                499,
                0,
                100,
                false,
                Some(bd_sub),
                Some(&ctx_p10.ranks),
                Some(&ctx_p10),
            )
            .is_err(),
            "sub-cent fractional deficit on integer-cent divisible layer must fail"
        );
    }

    #[test]
    fn r11_domain1_pot_layer_regressions() {
        let mk_seat = |seat_no: u8, name: &str, stack: Units, cards: &str| crate::RawSeat {
            seat_no,
            player_name: name.into(),
            starting_stack: stack,
            bounty: 0,
            hole_cards: crate::HoleCards::parse_tokens(cards),
            is_hero: seat_no == 1,
            is_sitting_out: false,
            showed_hand: !cards.is_empty(),
            mucked_hand: false,
        };

        // R11-P1-08: 5-player 4-layer ($5/$4/$3/$2, rake $0.50, Main $4.90 only) across 7 feasible payouts.
        let mut b8 = crate::BoardSet::EMPTY;
        b8.set_board(
            0,
            &["As", "Ks", "Qh", "8d", "6c"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let seats8 = vec![
            mk_seat(1, "P1", 10_000, "2s 3s"),
            mk_seat(2, "P2", 20_000, "Ah Ad"),
            mk_seat(3, "P3", 30_000, "7d 4c"),
            mk_seat(4, "P4", 40_000, "Kc Qc"),
            mk_seat(5, "P5", 40_000, "4d 5d"),
        ];
        let layers8 = [
            ExactPotLayer { gross_units: 50_000, eligible_mask: 0b11111 },
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b11110 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b11100 },
            ExactPotLayer { gross_units: 20_000, eligible_mask: 0b11000 },
        ];
        let ctx8 = compute_nlh_showdown_context(crate::GameType::Nlh, &seats8, &b8, false).unwrap();
        let bd8 = DeclaredPotBreakdown {
            main_pot: Some(49_000),
            side_pots: &[],
        };
        let (_, solved_880) = check_joint_payout_feasibility_and_resolve_net(
            &layers8,
            &[0, 88_000, 0, 47_000, 0],
            &[],
            5_000,
            0,
            100,
            false,
            Some(bd8),
            Some(&ctx8.ranks),
            Some(&ctx8),
        )
        .expect("R11-P1-08 4-layer Main-only $8.80/$4.70 must pass");
        let solved_880_net = solved_880.unwrap();
        assert_eq!(solved_880_net[0], 49_000);
        assert_eq!(solved_880_net[1], 39_000);
        assert_eq!(solved_880_net[2] + solved_880_net[3], 47_000);
        assert!(solved_880_net
            .iter()
            .zip(layers8.iter())
            .all(|(&n, l)| n >= 0 && n <= l.gross_units && n % 100 == 0));

        for p2_col in [85_000, 86_000, 87_000, 87_667, 88_000, 88_500, 89_000] {
            let p4_col = 135_000 - p2_col;
            let res = check_joint_payout_feasibility_and_resolve_net(
                &layers8,
                &[0, p2_col, 0, p4_col, 0],
                &[],
                5_000,
                0,
                100,
                false,
                Some(bd8),
                Some(&ctx8.ranks),
                Some(&ctx8),
            )
            .unwrap_or_else(|e| panic!("Main-only 4-layer failed on P2={p2_col}, P4={p4_col}: {e}"));
            let vec_net = res.1.unwrap();
            assert_eq!(vec_net[0], 49_000);
            assert_eq!(vec_net[0] + vec_net[1], p2_col);
            assert_eq!(vec_net[2] + vec_net[3], p4_col);
        }

        // R11-P1-09: Disjoint-card 1-card tie impossibility (Ah 2h 4h 6h 8s: P1 [3h] vs P2 [5h] -> 0 ties)
        let mut b9 = crate::BoardSet::EMPTY;
        b9.set_board(
            0,
            &["Ah", "2h", "4h", "6h", "8s"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let seats9 = vec![
            mk_seat(1, "P1", 20_000, "3h"),
            mk_seat(2, "P2", 20_000, "5h"),
        ];
        let layers9 = [ExactPotLayer { gross_units: 40_000, eligible_mask: 0b11 }];
        let ctx9 = compute_nlh_showdown_context(crate::GameType::Nlh, &seats9, &b9, false).unwrap();
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &layers9,
                &[19_500, 19_500],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&ctx9.ranks),
                Some(&ctx9),
            )
            .is_err(),
            "R11-P1-09: P1 [3h] vs P2 [5h] on 4-heart board can never tie"
        );

        // R11-P1-10: Forced-board 1-card winner preserved (`8s 9s Ts Js Qs`, P1 [2c 3c] vs P2 [Ks])
        let mut b10 = crate::BoardSet::EMPTY;
        b10.set_board(
            0,
            &["8s", "9s", "Ts", "Js", "Qs"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let seats10 = vec![
            mk_seat(1, "P1", 20_000, "2c 3c"),
            mk_seat(2, "P2", 20_000, "Ks"),
        ];
        let ctx10 = compute_nlh_showdown_context(crate::GameType::Nlh, &seats10, &b10, false).unwrap();
        assert_eq!(
            check_joint_payout_feasibility_with_showdown(
                &layers9,
                &[0, 39_000],
                &[],
                1_000,
                0,
                100,
                false,
                None,
                Some(&ctx10.ranks),
                Some(&ctx10),
            ),
            Ok(false),
            "R11-P1-10: P2 [Ks] guarantees K-high straight flush over Q-high SF board"
        );

        // R11-P1-11: Sweep B ($0.0499..$0.0601 with fixed net layers $3.98/$2.98/$1.98) -> ONLY $0.0600 passes!
        let mut b11 = crate::BoardSet::EMPTY;
        b11.set_board(
            0,
            &["Ad", "Kd", "Qd", "Jd", "2c"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let seats11 = vec![
            mk_seat(1, "P1", 10_000, "5c 6h"),
            mk_seat(2, "P2", 20_000, "7s 8c"),
            mk_seat(3, "P3", 45_000, "As Ks"),
            mk_seat(4, "P4", 45_000, "Ah Kh"),
        ];
        let layers11 = [
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b1111 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b1110 },
            ExactPotLayer { gross_units: 20_000, eligible_mask: 0b1100 },
        ];
        let ctx11 = compute_nlh_showdown_context(crate::GameType::Nlh, &seats11, &b11, false).unwrap();
        let bd11 = DeclaredPotBreakdown {
            main_pot: Some(39_800),
            side_pots: &[29_800, 19_800],
        };
        let mut accepted = Vec::new();
        for rake in 499..=601 {
            if check_joint_payout_feasibility_with_showdown(
                &layers11,
                &[0, 0, 44_700, 44_700],
                &[],
                rake,
                0,
                100,
                false,
                Some(bd11),
                Some(&ctx11.ranks),
                Some(&ctx11),
            )
            .is_ok()
            {
                accepted.push(rake);
            }
        }
        assert_eq!(accepted, vec![600], "Sweep B must ONLY accept exact rake=600 ($0.0600)");
    }

    #[test]
    fn r12_domain1_pot_layer_and_showdown_regressions() {
        // R12-P1-03: inline `no rake` and colon/trailing `no rake` must set has_explicit_rake = true.
        let s_inline = parse_summary_pot_line_strict("Total pot $57.00 No rake");
        assert!(s_inline.first_error().is_none(), "{s_inline:?}");
        assert!(s_inline.has_explicit_rake, "inline `No rake` must mark explicit rake");
        assert_eq!(s_inline.rake, 0);
        assert_eq!(s_inline.total_pot, Some(Ok(570_000)));

        let s_pipe = parse_summary_pot_line_strict("Main pot $57.00 | no rake.");
        assert!(s_pipe.first_error().is_none(), "{s_pipe:?}");
        assert!(s_pipe.has_explicit_rake);
        assert_eq!(s_pipe.rake, 0);

        let s_colon = parse_summary_pot_line_strict("Total pot $57.00 | Rake: $3.00");
        assert!(s_colon.first_error().is_none(), "{s_colon:?}");
        assert!(s_colon.has_explicit_rake);
        assert_eq!(s_colon.rake, 30_000);

        let s_none = parse_summary_pot_line_strict("Total pot $57.00 | Main pot $57.00");
        assert!(s_none.first_error().is_none(), "{s_none:?}");
        assert!(!s_none.has_explicit_rake);

        let s_contradict = parse_summary_pot_line_strict("Total pot $57.00 | No rake | Rake $1.00");
        assert!(s_contradict.fee_error.is_some());

        // R12-P1-06: Unicode NBSP / figure / narrow whitespace must normalize cleanly.
        let s_nbsp = parse_summary_pot_line_strict(
            "Main\u{00A0}pot\u{2007}$4.00 | Side\u{202F}pot\u{00A0}1\u{00A0}$2.00 | No\u{00A0}rake",
        );
        assert!(s_nbsp.first_error().is_none(), "{s_nbsp:?}");
        assert_eq!(s_nbsp.main_pot, Some(40_000));
        assert_eq!(s_nbsp.side_pots, vec![20_000]);
        assert!(s_nbsp.has_explicit_rake);

        // R12-P1-13: 5-player 4-layer tied side pots with 3 odd cents (water-fill alone fails `$4.30 / $4.27`).
        let mk_seat = |seat_no: u8, name: &str, stack: crate::Units, cards_s: &str| crate::RawSeat {
            seat_no,
            player_name: name.to_string(),
            starting_stack: stack,
            bounty: 0,
            hole_cards: if cards_s.is_empty() {
                crate::HoleCards::EMPTY
            } else {
                crate::HoleCards::parse_tokens(cards_s)
            },
            is_hero: false,
            is_sitting_out: false,
            showed_hand: !cards_s.is_empty(),
            mucked_hand: false,
        };
        let mut b13 = crate::BoardSet::EMPTY;
        b13.set_board(
            0,
            &["Ah", "Kd", "Qc", "Js", "2h"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let seats13 = vec![
            mk_seat(1, "P1", 10_000, "Th 9d"),
            mk_seat(2, "P2", 20_000, "3c 4c"),
            mk_seat(3, "P3", 30_000, "5c 6c"),
            mk_seat(4, "P4", 40_000, "Ks Qd"),
            mk_seat(5, "P5", 40_000, "Kh Qh"),
        ];
        let layers13 = [
            ExactPotLayer { gross_units: 50_000, eligible_mask: 0b11111 },
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b11110 },
            ExactPotLayer { gross_units: 30_000, eligible_mask: 0b11100 },
            ExactPotLayer { gross_units: 20_000, eligible_mask: 0b11000 },
        ];
        let ctx13 = compute_nlh_showdown_context(crate::GameType::Nlh, &seats13, &b13, false).unwrap();
        let col13 = [49_000, 0, 0, 43_000, 42_700];
        let bd13_main_only = DeclaredPotBreakdown {
            main_pot: Some(49_000),
            side_pots: &[],
        };
        check_joint_payout_feasibility_with_showdown(
            &layers13,
            &col13,
            &[],
            5_300,
            0,
            100,
            false,
            Some(bd13_main_only),
            Some(&ctx13.ranks),
            Some(&ctx13),
        )
        .expect("R12-P1-13: Main-only 4-layer tie with 3 odd cents ($4.30 vs $4.27) must pass");

        let bd13_full = DeclaredPotBreakdown {
            main_pot: Some(49_000),
            side_pots: &[37_900, 28_900, 18_900],
        };
        check_joint_payout_feasibility_with_showdown(
            &layers13,
            &col13,
            &[],
            5_300,
            0,
            100,
            false,
            Some(bd13_full),
            Some(&ctx13.ranks),
            Some(&ctx13),
        )
        .expect("R12-P1-13: Full declared 4-layer breakdown must also pass");

        // All 28 odd-parity combinations for 3 tied side-pot layers (k = 2, P4 vs P5) with Main-only hint:
        // Wait: 3 layers with (40k,30k,20k) -> feasible parity splits (d0+d1+d2) = 0,1,2,3 cents diff.
        // Specifically target 85_700 can split as (42_900,42_800) [diff=1], (43_000,42_700) [diff=3], NOT diff=5.
        for diff_cents in [1i64, 3] {
            let p4 = (85_700 + diff_cents * 100) / 2;
            let p5 = 85_700 - p4;
            let cols = [49_000, 0, 0, p4, p5];
            check_joint_payout_feasibility_with_showdown(
                &layers13,
                &cols,
                &[],
                5_300,
                0,
                100,
                false,
                Some(bd13_main_only),
                Some(&ctx13.ranks),
                Some(&ctx13),
            )
            .unwrap_or_else(|e| panic!("diff_cents={diff_cents} must pass: {e}"));
        }
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &layers13,
                &[49_000, 0, 0, 43_100, 42_600],
                &[],
                5_300,
                0,
                100,
                false,
                Some(bd13_main_only),
                Some(&ctx13.ranks),
                Some(&ctx13),
            )
            .is_err(),
            "3 side layers cannot produce $0.05 odd-chip skew between 2 tied winners"
        );

        // R12-P1-14: Global hidden-hand pigeonhole — only [As] and [Ks] beat [8s..Qs] SF board, so 2 hidden cannot tie while P1 loses.
        let mut b14 = crate::BoardSet::EMPTY;
        b14.set_board(
            0,
            &["8s", "9s", "Ts", "Js", "Qs"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let seats14 = vec![
            mk_seat(1, "P1", 10_000, "2c 3d"),
            mk_seat(2, "P2", 10_000, ""),
            mk_seat(3, "P3", 10_000, ""),
        ];
        let layers14 = [ExactPotLayer { gross_units: 30_000, eligible_mask: 0b111 }];
        let ctx14 = compute_nlh_showdown_context(crate::GameType::Nlh, &seats14, &b14, false).unwrap();
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &layers14,
                &[0, 15_000, 15_000],
                &[],
                0,
                0,
                100,
                false,
                None,
                Some(&ctx14.ranks),
                Some(&ctx14),
            )
            .is_err(),
            "R12-P1-14: two hidden hands cannot tie above P1 [2c 3d] on [8s..Qs] board (As > Ks)"
        );
        assert_eq!(
            check_joint_payout_feasibility_with_showdown(
                &layers14,
                &[0, 30_000, 0],
                &[],
                0,
                0,
                100,
                false,
                None,
                Some(&ctx14.ranks),
                Some(&ctx14),
            ),
            Ok(false),
            "R12-P1-14 control: single hidden winner holding [As]/[Ks] IS feasible without split"
        );

        // R12-P1-15: Two 1-card partial hands competing for the single remaining nut card (`Ac`) cannot both tie beating `[Kc 4h]`.
        let mut b15 = crate::BoardSet::EMPTY;
        b15.set_board(
            0,
            &["2c", "5c", "7c", "9c", "Jd"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let seats15 = vec![
            mk_seat(1, "P1", 10_000, "2d"),
            mk_seat(2, "P2", 10_000, "3d"),
            mk_seat(3, "P3", 10_000, "Kc 4h"),
        ];
        let layers15 = [ExactPotLayer { gross_units: 30_000, eligible_mask: 0b111 }];
        let ctx15 = compute_nlh_showdown_context(crate::GameType::Nlh, &seats15, &b15, false).unwrap();
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &layers15,
                &[15_000, 15_000, 0],
                &[],
                0,
                0,
                100,
                false,
                None,
                Some(&ctx15.ranks),
                Some(&ctx15),
            )
            .is_err(),
            "R12-P1-15: only ONE Ac exists in deck, so [2d] and [3d] cannot both beat [Kc 4h]"
        );
        assert_eq!(
            check_joint_payout_feasibility_with_showdown(
                &layers15,
                &[30_000, 0, 0],
                &[],
                0,
                0,
                100,
                false,
                None,
                Some(&ctx15.ranks),
                Some(&ctx15),
            ),
            Ok(false),
            "R12-P1-15 control: [2d] alone holding [Ac] beating [Kc 4h] IS feasible without split"
        );

        // Exact Astra R12 counterexamples for P1-03 (trailing period on `No rake`), P1-13 (all 4 layers tied),
        // P1-14 (`P3 [4h 5h]` vs two hidden winners), and P1-15 (multi-layer `P1=[2c], P2=[3d], P3=[4h 5h]` on `8s..Qs`).
        let s_total_dot = parse_summary_pot_line_strict("Total pot $57.00 No rake.");
        assert!(s_total_dot.has_explicit_rake && s_total_dot.rake == 0 && s_total_dot.first_error().is_none());

        let mut b13_alltie = crate::BoardSet::EMPTY;
        b13_alltie.set_board(
            0,
            &["As", "Kh", "Qh", "7d", "2s"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let seats13_alltie = vec![
            mk_seat(1, "P1", 10_000, "4s 6c"),
            mk_seat(2, "P2", 20_000, "Th 2d"),
            mk_seat(3, "P3", 30_000, "5c 6h"),
            mk_seat(4, "P4", 40_000, "Kc Qc"),
            mk_seat(5, "P5", 40_000, "Kd Qd"),
        ];
        let ctx13_alltie =
            compute_nlh_showdown_context(crate::GameType::Nlh, &seats13_alltie, &b13_alltie, false)
                .unwrap();
        check_joint_payout_feasibility_with_showdown(
            &layers13,
            &[0, 0, 0, 67_500, 67_200],
            &[],
            5_300,
            0,
            100,
            false,
            Some(bd13_main_only),
            Some(&ctx13_alltie.ranks),
            Some(&ctx13_alltie),
        )
        .expect("R12-P1-13 exact all-4-layer tied P4=$6.75 / P5=$6.72 with Main pot $4.90 only must pass");

        let seats14_exact = vec![
            mk_seat(1, "P1", 20_000, ""),
            mk_seat(2, "P2", 20_000, ""),
            mk_seat(3, "P3", 20_000, "4h 5h"),
        ];
        let layers14_exact = [ExactPotLayer { gross_units: 60_000, eligible_mask: 0b111 }];
        let ctx14_exact =
            compute_nlh_showdown_context(crate::GameType::Nlh, &seats14_exact, &b14, false).unwrap();
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &layers14_exact,
                &[30_000, 30_000, 0],
                &[],
                0,
                0,
                100,
                false,
                None,
                Some(&ctx14_exact.ranks),
                Some(&ctx14_exact),
            )
            .is_err(),
            "R12-P1-14 exact: two hidden winners beating P3 [4h 5h] on [8s..Qs] (As > Ks) must reject"
        );
        assert_eq!(
            check_joint_payout_feasibility_with_showdown(
                &layers14_exact,
                &[20_000, 20_000, 20_000],
                &[],
                0,
                0,
                100,
                false,
                None,
                Some(&ctx14_exact.ranks),
                Some(&ctx14_exact),
            ),
            Ok(true),
            "R12-P1-14 exact control: 3-way board chop passes"
        );

        let seats15_exact = vec![
            mk_seat(1, "P1", 20_000, "2c"),
            mk_seat(2, "P2", 40_000, "3d"),
            mk_seat(3, "P3", 40_000, "4h 5h"),
        ];
        let layers15_exact = [
            ExactPotLayer { gross_units: 60_000, eligible_mask: 0b111 },
            ExactPotLayer { gross_units: 40_000, eligible_mask: 0b110 },
        ];
        let ctx15_exact =
            compute_nlh_showdown_context(crate::GameType::Nlh, &seats15_exact, &b14, false).unwrap();
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &layers15_exact,
                &[60_000, 40_000, 0],
                &[],
                0,
                0,
                100,
                false,
                None,
                Some(&ctx15_exact.ranks),
                Some(&ctx15_exact),
            )
            .is_err(),
            "R12-P1-15 exact: P1=[2c] > P2=[3d] > P3=[4h 5h] on [8s..Qs] is physically impossible"
        );
        let seats15_ok = vec![
            mk_seat(1, "P1", 20_000, "Ks 2c"),
            mk_seat(2, "P2", 40_000, "3d"),
            mk_seat(3, "P3", 40_000, "4h 5h"),
        ];
        let ctx15_ok =
            compute_nlh_showdown_context(crate::GameType::Nlh, &seats15_ok, &b14, false).unwrap();
        assert_eq!(
            check_joint_payout_feasibility_with_showdown(
                &layers15_exact,
                &[60_000, 20_000, 20_000],
                &[],
                0,
                0,
                100,
                false,
                None,
                Some(&ctx15_ok.ranks),
                Some(&ctx15_ok),
            ),
            Ok(true),
            "R12-P1-15 exact control: P1=[Ks 2c] wins main, P2/P3 chop side"
        );

        // R13-P1-01: 5 or 6 hidden ace-needing winners against P6 [4h Kh] on [2s 2c 2h 2d 3d] MUST fail closed!
        let mut b_quad2 = crate::BoardSet::EMPTY;
        b_quad2.set_board(
            0,
            &["2s", "2c", "2h", "2d", "3d"]
                .iter()
                .map(|c| crate::Card::parse(c).unwrap())
                .collect::<Vec<_>>(),
        );
        let seats_5ace = vec![
            mk_seat(1, "P1", 50_000, ""),
            mk_seat(2, "P2", 50_000, ""),
            mk_seat(3, "P3", 50_000, ""),
            mk_seat(4, "P4", 50_000, ""),
            mk_seat(5, "P5", 50_000, ""),
            mk_seat(6, "P6", 50_000, "4h Kh"),
        ];
        let layers_6 = [ExactPotLayer { gross_units: 300_000, eligible_mask: 0b111_111 }];
        let ctx_5ace =
            compute_nlh_showdown_context(crate::GameType::Nlh, &seats_5ace, &b_quad2, false).unwrap();
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &layers_6,
                &[60_000, 60_000, 60_000, 60_000, 60_000, 0],
                &[],
                0,
                0,
                100,
                false,
                None,
                Some(&ctx_5ace.ranks),
                Some(&ctx_5ace),
            )
            .is_err(),
            "R13-P1-01: 5 hidden ace winners impossible (only 4 aces exist)"
        );
        assert!(
            check_joint_payout_feasibility_with_showdown(
                &layers_6,
                &[50_000, 50_000, 50_000, 50_000, 50_000, 50_000],
                &[],
                0,
                0,
                100,
                false,
                None,
                Some(&ctx_5ace.ranks),
                Some(&ctx_5ace),
            )
            .is_err(),
            "R13-P1-01: 6-way tie at K-high cannot give 5 hidden players K+x vs exposed Kh"
        );
        let layers_4ok = [ExactPotLayer { gross_units: 240_000, eligible_mask: 0b011_111 }];
        let seats_4ace = vec![
            mk_seat(1, "P1", 40_000, ""),
            mk_seat(2, "P2", 40_000, ""),
            mk_seat(3, "P3", 40_000, ""),
            mk_seat(4, "P4", 40_000, ""),
            mk_seat(5, "P5", 40_000, "4h Kh"),
        ];
        let ctx_4ace =
            compute_nlh_showdown_context(crate::GameType::Nlh, &seats_4ace, &b_quad2, false).unwrap();
        assert_eq!(
            check_joint_payout_feasibility_with_showdown(
                &layers_4ok,
                &[60_000, 60_000, 60_000, 60_000, 0],
                &[],
                0,
                0,
                100,
                false,
                None,
                Some(&ctx_4ace.ranks),
                Some(&ctx_4ace),
            ),
            Ok(true),
            "R13-P1-01 control: 4 hidden ace winners IS feasible"
        );

        // R13-P1-05 & P1-09 unit checks in pot_layers
        for bad_sum in [
            "Total pot 6€ | No rake. Rake: 999€",
            "No rake Jackpot 999€",
            "Rake $3.00 No rake",
            "Rake $3.00 Total pot: $999",
        ] {
            assert!(
                parse_summary_pot_line_strict(bad_sum).first_error().is_some(),
                "R13-P1-05 must reject unpiped contradictory summary: {bad_sum}"
            );
        }
        assert!(parse_collect_side_pot_index("").is_ok());
        assert!(parse_collect_side_pot_index("-1").is_ok());
        assert!(parse_collect_side_pot_index(" 2").is_ok());
        assert!(parse_collect_side_pot_index(" on board 1").is_ok());
        assert!(parse_collect_side_pot_index("-0").is_err());
        assert!(parse_collect_side_pot_index("-xyz").is_err());
        assert!(parse_collect_side_pot_index("-18446744073709551616").is_err());

        // Direct Edmonds blossom checks: odd cycle K_3 (max matching 1) & C_5 + tail (max matching 3 vs greedy 2)
        let k3 = [(0u8, 1u8), (1, 2), (2, 0)];
        assert!(edmonds_find_matching(&k3, 0, 1).is_some());
        assert!(edmonds_find_matching(&k3, 0, 2).is_none());
        let c5_tail = [(1u8, 2u8), (2, 3), (3, 4), (4, 5), (5, 1), (0, 1), (3, 6)];
        let m3 = edmonds_find_matching(&c5_tail, 0, 3).expect("blossom C5+tails has size-3 matching");
        assert_eq!(m3.count_ones(), 6);
        assert!(edmonds_find_matching(&c5_tail, 0, 4).is_none());
        // 4 Aces star-like edges with 5-edge demand
        let aces = [
            (0u8, 10u8), (0, 11), (0, 12),
            (1, 10), (1, 11), (1, 12),
            (2, 10), (2, 11), (2, 12),
            (3, 10), (3, 11), (3, 12),
        ];
        assert_eq!(edmonds_find_matching(&aces, 0, 3).map(|m| m.count_ones()), Some(6));
        assert!(edmonds_find_matching(&aces, 0, 4).is_none());
        let aces4 = [
            (0u8, 10u8), (0, 11), (0, 12), (0, 13),
            (1, 10), (1, 11), (1, 12), (1, 13),
            (2, 10), (2, 11), (2, 12), (2, 13),
            (3, 10), (3, 11), (3, 12), (3, 13),
        ];
        assert_eq!(edmonds_find_matching(&aces4, 0, 4).map(|m| m.count_ones()), Some(8));
        assert!(edmonds_find_matching(&aces4, 0, 5).is_none());
    }
}
