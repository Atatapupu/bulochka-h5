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
        self.fee_error.clone()
    }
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

        // Case 1: `Side pot-N ...` or `Side pot(N) ...`
        if after.starts_with('-') || after.starts_with('(') {
            let delim_open = after.as_bytes()[0];
            let rest_delim = &after[1..];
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
    while let Some(rel) = find_ascii_ci(&frag[cursor..], "main pot ") {
        let after_start = cursor + rel + "main pot ".len();
        cursor = after_start;
        let Some(rest) = frag.get(after_start..) else {
            break;
        };
        let mut slice = rest;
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
/// Never stops early at `Rake`, checks every `|` segment, validates explicit side-pot indices
/// (`1..=K` contiguous without duplicates), and rejects malformed numbers.
pub fn parse_summary_pot_line_strict(line: &str) -> SummaryPotLine {
    let mut out = SummaryPotLine::default();
    let mut side_map: BTreeMap<u8, Units> = BTreeMap::new();
    let mut next_seq: u8 = 1;
    let mut saw_total_pot = false;

    let check_fee_fragment = |label: &str, rest: &str, out: &mut SummaryPotLine, side_map: &mut BTreeMap<u8, Units>, next_seq: &mut u8| -> Option<Units> {
        if find_ascii_ci(rest, "total pot ").is_some() && !matches!(out.total_pot, Some(Err(_))) {
            out.total_pot = Some(Err("duplicate inline Total pot declaration".to_string()));
        }
        scan_main_pot_in_fragment(rest, out);
        scan_side_pots_in_fragment(rest, side_map, next_seq, &mut out.side_pots_error);
        match parse_leading_units_local(rest) {
            Some(u) if u < 0 => {
                if out.fee_error.is_none() {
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

    for raw_part in line.split(['|', '\r', '\n']) {
        let s = raw_part.trim();
        if s.is_empty() {
            continue;
        }
        if starts_with_ascii_ci(s, "total pot ") {
            let rest = &s["total pot ".len()..];
            if saw_total_pot {
                if !matches!(out.total_pot, Some(Err(_))) {
                    out.total_pot = Some(Err("duplicate Total pot declaration".to_string()));
                }
            } else {
                saw_total_pot = true;
                if find_ascii_ci(rest, "total pot ").is_some() {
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
            scan_main_pot_in_fragment(rest, &mut out);
            scan_side_pots_in_fragment(rest, &mut side_map, &mut next_seq, &mut out.side_pots_error);
        } else if starts_with_ascii_ci(s, "main pot ") {
            if find_ascii_ci(s, "total pot ").is_some() && !matches!(out.total_pot, Some(Err(_))) {
                out.total_pot = Some(Err("unexpected inline Total pot declaration".to_string()));
            }
            scan_main_pot_in_fragment(s, &mut out);
            scan_side_pots_in_fragment(s, &mut side_map, &mut next_seq, &mut out.side_pots_error);
        } else if starts_with_ascii_ci(s, "side pot") {
            if find_ascii_ci(s, "total pot ").is_some() && !matches!(out.total_pot, Some(Err(_))) {
                out.total_pot = Some(Err("unexpected inline Total pot declaration".to_string()));
            }
            scan_side_pots_in_fragment(s, &mut side_map, &mut next_seq, &mut out.side_pots_error);
        } else if starts_with_ascii_ci(s, "rake ") {
            let rest = &s["rake ".len()..];
            if let Some(u) = check_fee_fragment("Rake", rest, &mut out, &mut side_map, &mut next_seq) {
                out.rake = u;
            }
        } else if starts_with_ascii_ci(s, "splash fee ") {
            let rest = &s["splash fee ".len()..];
            if let Some(u) = check_fee_fragment("Splash fee", rest, &mut out, &mut side_map, &mut next_seq) {
                out.splash_fee = u;
            }
        } else if starts_with_ascii_ci(s, "jackpot ")
            || starts_with_ascii_ci(s, "bingo ")
            || starts_with_ascii_ci(s, "fortune ")
        {
            let skip = s.find(' ').map_or(0, |p| p + 1);
            let label = &s[..skip.saturating_sub(1)];
            let rest = &s[skip..];
            if let Some(u) = check_fee_fragment(label, rest, &mut out, &mut side_map, &mut next_seq) {
                out.jackpot += u;
            }
        } else if starts_with_ascii_ci(s, "tax ") {
            let rest = &s["tax ".len()..];
            if let Some(u) = check_fee_fragment("Tax", rest, &mut out, &mut side_map, &mut next_seq) {
                out.jackpot += u;
            }
        } else {
            if find_ascii_ci(s, "total pot ").is_some() && !matches!(out.total_pot, Some(Err(_))) {
                out.total_pot = Some(Err("unexpected inline Total pot declaration".to_string()));
            }
            // Even inside unrecognized summary segments, scan for any inline Main/Side pot clauses.
            scan_main_pot_in_fragment(s, &mut out);
            scan_side_pots_in_fragment(s, &mut side_map, &mut next_seq, &mut out.side_pots_error);
        }
    }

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

    out
}

/// Finds the `Total pot ...` line under `*** SUMMARY ***` in raw text and parses it strictly.
pub fn parse_declared_pots_from_raw_text(raw_text: &str) -> Option<SummaryPotLine> {
    if raw_text.is_empty() {
        return None;
    }
    let mut in_summary = false;
    let mut found: Option<SummaryPotLine> = None;
    for raw_line in raw_text.lines() {
        let l = raw_line.trim();
        if l.starts_with("*** SUMMARY ***") {
            in_summary = true;
            continue;
        }
        if !in_summary {
            continue;
        }
        if starts_with_ascii_ci(l, "total pot ") {
            if let Some(ref mut sp) = found {
                if !matches!(sp.total_pot, Some(Err(_))) {
                    sp.total_pot = Some(Err("duplicate Total pot line".to_string()));
                }
            } else {
                found = Some(parse_summary_pot_line_strict(l));
            }
        }
    }
    found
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
                    || alive.iter().any(|&j| j < n && live_in[j] > 0))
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
    let Some(mp_raw) = decl.main_pot else {
        return ClassifiedDeclaredPots::None;
    };
    let mp = mp_raw as i128;
    let ct = chip_tolerance as i128;
    let total_gross: i128 = eff_g.iter().sum();
    let total_net: i128 = (total_gross - fees_nn.max(0)).max(0);
    let splash_tol0 = if splash_bonus > 0 { ct } else { 0 };
    let gross_matches_main = |val: i128| -> bool {
        (val - eff_g[0]).abs() <= splash_tol0
            || (splash_bonus > 0 && (val - (eff_g[0] - splash_bonus)).abs() <= ct)
    };

    if decl.side_pots.is_empty() {
        if n_layers == 1 {
            if gross_matches_main(mp) {
                return ClassifiedDeclaredPots::Gross;
            }
            if fees_nn > 0 && (mp - total_net).abs() <= ct {
                return ClassifiedDeclaredPots::Net(vec![mp_raw]);
            }
            let diff = (mp - total_net).abs().max(1).min(i64::MAX as i128) as Units;
            return ClassifiedDeclaredPots::Invalid(diff);
        }
        if gross_matches_main(mp) {
            return ClassifiedDeclaredPots::None;
        }
        let lo0 = (eff_g[0] - fees_nn.max(0)).max(0) - splash_tol0;
        let hi0 = eff_g[0] + splash_tol0;
        if fees_nn > 0 && mp >= lo0 && mp <= hi0 {
            return ClassifiedDeclaredPots::None;
        }
        let diff = (mp - eff_g[0]).abs().max(1).min(i64::MAX as i128) as Units;
        return ClassifiedDeclaredPots::Invalid(diff);
    }

    if decl.side_pots.len() + 1 != n_layers {
        return ClassifiedDeclaredPots::None;
    }

    let mut dec_vec = Vec::with_capacity(n_layers);
    dec_vec.push(mp);
    for &sp in decl.side_pots {
        dec_vec.push(sp as i128);
    }
    let dec_sum: i128 = dec_vec.iter().sum();

    let side_gross_exact = (1..n_layers).all(|r| dec_vec[r] == eff_g[r]);
    if side_gross_exact && gross_matches_main(dec_vec[0]) {
        return ClassifiedDeclaredPots::Gross;
    }

    if fees_nn > 0 {
        let sum_tol = if splash_bonus > 0 {
            (n_layers as i128) * ct
        } else {
            ct
        };
        if (dec_sum - total_net).abs() <= sum_tol {
            let mut bounds_ok = true;
            for r in 0..n_layers {
                let layer_tol = if r == 0 && splash_bonus > 0 { ct } else { 0 };
                let lo_r = (eff_g[r] - fees_nn).max(0) - layer_tol;
                let hi_r = eff_g[r] + layer_tol;
                if dec_vec[r] < lo_r || dec_vec[r] > hi_r {
                    bounds_ok = false;
                    break;
                }
            }
            if bounds_ok {
                return ClassifiedDeclaredPots::Net(
                    dec_vec.into_iter().map(|v| v as Units).collect(),
                );
            }
        }
    }

    let diff = (dec_sum - total_net).abs().max(1).min(i64::MAX as i128) as Units;
    ClassifiedDeclaredPots::Invalid(diff)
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
    let mut layer_tols = [0i128; MAX_EXACT_LAYERS];
    let mut shares = [0i128; MAX_EXACT_LAYERS];
    let mut raked_layers = 0i128;
    for r in 0..n_layers {
        let kr = subsets[r].count_ones() as i128;
        if kr <= 0 {
            if net_g[r] > chip_tolerance as i128 {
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
            chip_tolerance as i128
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

    let global_tol: i128 = if has_split || splash_dropped > 0 || fees > 0 {
        let mul = (raked_layers.max(1)).max(if has_split { 1 } else { 0 });
        (chip_tolerance as i128) * mul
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

fn verify_multi_layer_raked_laminar(
    n_layers: usize,
    eff_g: &[i128; MAX_EXACT_LAYERS],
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
        net_lo: i128,
        net_hi: i128,
        split_layers: i128,
        gross_indiv_layers: i128,
        has_splash: bool,
        has_split_or_splash: bool,
    }

    let mut supers: Vec<SuperLayer> = Vec::with_capacity(n_layers);
    for r in 0..n_layers {
        let w = subsets[r];
        if w == 0 {
            if eff_g[r] > fees_nn {
                return Some(false);
            }
            continue;
        }
        let k = w.count_ones() as i128;
        if k <= 0 || k > 10 || (Q % k) != 0 {
            return None;
        }
        let layer_splash = r == 0 && splash_dropped > 0;
        let split_or_splash = k >= 2 || layer_splash;
        let is_gross_indiv = i128::from(k >= 2 && split_q > 0 && (eff_g[r] % (k * split_q)) != 0);
        let splash_tol = if layer_splash { split_q } else { 0 };
        let odd_slack = if k >= 2 { (k - 1) * split_q } else { 0 };
        let mut r_lo = (eff_g[r] - fees_nn).max(0);
        let mut r_hi = eff_g[r];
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
            existing.gross += eff_g[r];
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
                gross: eff_g[r],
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
        g.net_lo = g.net_lo.max((g.gross - fees_nn).max(0));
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
        && (fees_nn % split_q == 0)
        && eff_g[..n_layers].iter().all(|&g| g % split_q == 0)
        && w_seats.iter().all(|&s| (collected[s] as i128) % split_q == 0);
    let max_raked_quanta = if split_q > 0 && fees_nn > 0 {
        fees_nn / split_q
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
    for &r_g in &eff_g[..n_layers] {
        if r_g < 0 || (r_g % split_q) != 0 {
            return DiscreteExactResult::NotApplicable;
        }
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
    let mut g_q = [0i128; MAX_EXACT_LAYERS];
    for r in 0..n_layers {
        g_q[r] = eff_g[r] / split_q;
    }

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

    let tol_q = i128::from(any_split || splash_dropped > 0);
    if total_col_q > total_gross_q || (total_col_q - (total_gross_q - fee_q)).abs() > tol_q {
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
                let upgradable_cnt = lg.iter().filter(|t| t.1 > 0).count() as i128;
                steps.push(ChainStepInfo {
                    own_mask,
                    q_max: g.q_max,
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
                    steps[pos].p_hi = steps[pos].p_hi.min(steps[pos].q_max);
                } else {
                    let prev_lo = steps[pos - 1].p_lo;
                    let prev_hi = steps[pos - 1].p_hi;
                    steps[pos].p_lo = steps[pos].p_lo.max(prev_lo);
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
                steps[pos].p_lo = steps[pos].p_lo.max(next_lo.saturating_sub(next_q));
                steps[pos].p_hi = steps[pos].p_hi.min(next_hi);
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
            let min_p = step.p_lo.max(p_before);
            let max_p = step.p_hi.min(p_before + step.q_max);
            if min_p > max_p {
                return Some(false);
            }

            // Dominance-reduced candidate list on monotone block-push chains:
            // push `max_p`, all upgradable-threshold values `p_before + q_max - u` (1..=upgradable_cnt),
            // and `p_before`, sorted descending without duplicates (at most `MAX_EXACT_LAYERS + 2` branches).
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
            if pos > 0 {
                push_cand(p_before);
            }
            cands_p[..cand_len].sort_unstable_by(|a, b| b.cmp(a));

            for &p_val in &cands_p[..cand_len] {
                let q_val = p_val - p_before;
                let s_q = step.q_max - q_val;
                let mut upgrades_left = s_q.min(step.upgradable_cnt);
                let old_len = chosen_caps.len();
                for &(r, gq, gr, k) in &step.layer_g {
                    let cap_r = if gq > 0 && upgrades_left > 0 {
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
    if layers.is_empty() {
        return Ok(false);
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
        return Ok(false);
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

    if let Some(ranks) = nlh_showdown_ranks {
        for &(_, cls_mask) in &eq_classes {
            if cls_mask.count_ones() >= 2 {
                let mut cls_rk: Option<u32> = None;
                let mut m = cls_mask;
                while m != 0 {
                    let s = m.trailing_zeros() as usize;
                    m &= m - 1;
                    if let Some(rk) = ranks.get(s).copied().flatten() {
                        if let Some(prev) = cls_rk {
                            if prev != rk {
                                return Err(1);
                            }
                        } else {
                            cls_rk = Some(rk);
                        }
                    }
                }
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
    let split_q = (chip_tolerance.max(1) as i128).max(odd_chip_q);
    let mut declared_net_layers: Option<[i128; MAX_EXACT_LAYERS]> = None;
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
        ClassifiedDeclaredPots::Gross | ClassifiedDeclaredPots::None => {}
    }

    let mut l3_candidates: Vec<[i128; MAX_EXACT_LAYERS]> = Vec::new();
    if fees_nn > 0 && n_layers >= 3 {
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
            if (any_split || splash_dropped > 0) && total_col < dec_sum && (dec_sum - total_col) <= split_q {
                let dec_loss = (dec_sum - total_col) as Units;
                match verify_raked_laminar_discrete_exact(
                    n_layers,
                    &dec_net,
                    subsets,
                    &w_seats,
                    collected,
                    &explicit,
                    dec_loss,
                    splash_dropped,
                    split_q,
                ) {
                    DiscreteExactResult::Resolved(ans) => return ans,
                    DiscreteExactResult::NotApplicable => {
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
                }
            }
            if (any_split || splash_dropped > 0) && total_col > dec_sum && (total_col - dec_sum) <= split_q {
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
        // Enforce discrete integer-quantum feasibility across all raked laminar layers (`1..=MAX_EXACT_LAYERS`)
        // before falling back to interval heuristics for unaligned/branching layouts.
        match verify_raked_laminar_discrete_exact(
            n_layers,
            &eff_g,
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
                    nlh_showdown_ranks.and_then(|ranks| {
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
                nlh_showdown_ranks: Option<&[Option<u32>]>,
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

                    // Showdown ranks inside one tie-block must agree and sit strictly below `prev_block_rk`.
                    let mut blk_rk: Option<u32> = None;
                    let mut rk_ok = true;
                    for j in start_ci..=end_ci {
                        if let Some(rk) = class_rk[j] {
                            if let Some(prk) = blk_rk {
                                if prk != rk {
                                    rk_ok = false;
                                    break;
                                }
                            } else {
                                blk_rk = Some(rk);
                            }
                        }
                    }
                    if !rk_ok {
                        break;
                    }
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
                        if let (Some(ranks), Some(br)) = (nlh_showdown_ranks, blk_rk) {
                            let mut em = layers[r].eligible_mask & !sub;
                            while em != 0 {
                                let s = em.trailing_zeros() as usize;
                                em &= em - 1;
                                if let Some(lrk) = ranks.get(s).copied().flatten() {
                                    if lrk >= br {
                                        layers_ok = false;
                                        break;
                                    }
                                }
                            }
                            if !layers_ok {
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
                        nlh_showdown_ranks,
                        chosen,
                        check_fn,
                    ) {
                        return true;
                    }
                }
                false
            }

            let mut chosen = [0u32; MAX_EXACT_LAYERS];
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
                nlh_showdown_ranks,
                &mut chosen,
                &check_subsets,
            ) {
                return Ok(false);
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
                nlh_showdown_ranks,
                &mut chosen,
                &check_subsets,
            ) {
                return Ok(true);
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
                let rank_ok = if let Some(ranks) = nlh_showdown_ranks {
                    let mut win_rk: Option<u32> = None;
                    let mut ok = true;
                    let mut sm = sub;
                    while sm != 0 {
                        let s = sm.trailing_zeros() as usize;
                        sm &= sm - 1;
                        if let Some(rk) = ranks.get(s).copied().flatten() {
                            if let Some(prev) = win_rk {
                                if prev != rk {
                                    ok = false;
                                    break;
                                }
                            } else {
                                win_rk = Some(rk);
                            }
                        }
                    }
                    if ok {
                        if let Some(w_rk) = win_rk {
                            let mut em = layers[r].eligible_mask & !sub;
                            while em != 0 {
                                let s = em.trailing_zeros() as usize;
                                em &= em - 1;
                                if let Some(rk) = ranks.get(s).copied().flatten() {
                                    if rk >= w_rk {
                                        ok = false;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    ok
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

    let mut chosen = [0u32; MAX_EXACT_LAYERS];
    let mut cur_lo = [0i128; 32];
    let mut cur_hi = [0i128; 32];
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
        &check_subsets,
    ) {
        return Ok(false);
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
        &check_subsets,
    ) {
        return Ok(true);
    }

    Err(1)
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
}
