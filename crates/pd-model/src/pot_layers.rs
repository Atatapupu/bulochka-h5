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

/// Optional declared summary breakdown (`Main pot`, `Side pot...`) passed to joint feasibility validation.
#[derive(Copy, Clone, Debug)]
pub struct DeclaredPotBreakdown<'a> {
    pub main_pot: Option<Units>,
    pub side_pots: &'a [Units],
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

fn verify_fixed_net_assignment(
    n_layers: usize,
    net_g: &[i128],
    subsets: &[u32],
    w_seats: &[usize],
    collected: &[Units],
    explicit: &[[Units; 8]],
    fees: Units,
    splash_dropped: Units,
    chip_tolerance: Units,
) -> bool {
    if fees == 0 && splash_dropped == 0 {
        let total_collected: i128 = w_seats.iter().map(|&s| collected[s] as i128).sum();
        let total_net: i128 = net_g[..n_layers].iter().copied().sum();
        if total_collected != total_net {
            return false;
        }
        let all_mult = |m: i128| -> bool {
            net_g[..n_layers].iter().all(|&g| g % m == 0)
                && w_seats.iter().all(|&s| {
                    (collected[s] as i128) % m == 0
                        && (0..n_layers).all(|r| (explicit[s][r] as i128) % m == 0)
                })
        };
        let unit_scale_i = crate::UNIT_SCALE as i128;
        let q: i128 = if chip_tolerance >= crate::UNIT_SCALE && all_mult(unit_scale_i) {
            unit_scale_i
        } else if all_mult(100) {
            100
        } else {
            1
        };

        let mut lo = [0i128; 8];
        let mut hi = [0i128; 8];
        let mut rem = [0usize; 8];
        for r in 0..n_layers {
            let kr = subsets[r].count_ones() as i128;
            if kr == 0 {
                if net_g[r] != 0 {
                    return false;
                }
                continue;
            }
            if net_g[r] < 0 {
                return false;
            }
            let total_q = net_g[r] / q;
            let base_q = total_q / kr;
            let rem_q = (total_q % kr) as usize;
            lo[r] = base_q * q;
            hi[r] = lo[r] + if rem_q > 0 { q } else { 0 };
            rem[r] = rem_q;
        }

        let k_w = w_seats.len();
        if k_w > 32 || n_layers > 8 {
            return false;
        }
        let mut need = [0usize; 32];
        let mut layer_explicit_sum = [0i128; 8];
        let mut odd_free_mask = [0u32; 8];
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
            if layer_explicit_sum[r] > net_g[r] {
                return false;
            }
            if rem[r] > (odd_free_mask[r].count_ones() as usize) {
                return false;
            }
        }

        let mut rem_odd_layers = [0usize; 8];
        rem_odd_layers[..n_layers].copy_from_slice(&rem[..n_layers]);
        let mut suffix_avail = [[0usize; 32]; 9];
        for r in (0..n_layers).rev() {
            for wi in 0..k_w {
                suffix_avail[r][wi] =
                    suffix_avail[r + 1][wi] + usize::from((odd_free_mask[r] & (1u32 << wi)) != 0);
            }
        }

        fn dfs_odd(
            r: usize,
            n_layers: usize,
            k_w: usize,
            rem_odd: &[usize; 8],
            odd_free: &[u32; 8],
            suffix_avail: &[[usize; 32]; 9],
            need: &mut [usize; 32],
        ) -> bool {
            if r == n_layers {
                return need[..k_w].iter().all(|&n| n == 0);
            }
            for wi in 0..k_w {
                if need[wi] > suffix_avail[r][wi] {
                    return false;
                }
            }
            let target = rem_odd[r];
            if target == 0 {
                return dfs_odd(r + 1, n_layers, k_w, rem_odd, odd_free, suffix_avail, need);
            }
            let mut eligible_need_mask = 0u32;
            let mut m = odd_free[r];
            while m != 0 {
                let wi = m.trailing_zeros() as usize;
                m &= m - 1;
                if need[wi] > 0 {
                    eligible_need_mask |= 1u32 << wi;
                }
            }
            if (eligible_need_mask.count_ones() as usize) < target {
                return false;
            }
            let mut sub = eligible_need_mask;
            while sub > 0 {
                if (sub.count_ones() as usize) == target {
                    let mut dec = sub;
                    while dec != 0 {
                        let wi = dec.trailing_zeros() as usize;
                        dec &= dec - 1;
                        need[wi] -= 1;
                    }
                    if dfs_odd(r + 1, n_layers, k_w, rem_odd, odd_free, suffix_avail, need) {
                        return true;
                    }
                    let mut inc = sub;
                    while inc != 0 {
                        let wi = inc.trailing_zeros() as usize;
                        inc &= inc - 1;
                        need[wi] += 1;
                    }
                }
                sub = (sub - 1) & eligible_need_mask;
            }
            false
        }

        return dfs_odd(
            0,
            n_layers,
            k_w,
            &rem_odd_layers,
            &odd_free_mask,
            &suffix_avail,
            &mut need,
        );
    }

    let mut has_split = false;
    let mut layer_tols = [0i128; 8];
    let mut shares = [0i128; 8];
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
    eff_g: &[i128; 8],
    subsets: &[u32; 8],
    w_seats: &[usize],
    collected: &[Units],
    explicit: &[[Units; 8]],
    fees: Units,
    splash_dropped: Units,
    chip_tolerance: Units,
) -> bool {
    let total_gross = eff_g[0] + eff_g[1];
    let total_net = (total_gross - fees.max(0) as i128).max(0);
    let mut n0_min = (eff_g[0] - fees.max(0) as i128).max(0);
    let mut n0_max = eff_g[0];
    if n0_min > n0_max {
        return false;
    }

    let k0 = subsets[0].count_ones() as i128;
    let k1 = subsets[1].count_ones() as i128;
    if k0 <= 0 || k1 <= 0 {
        return false;
    }
    let tol0 = if k0 >= 2 || splash_dropped > 0 {
        chip_tolerance as i128
    } else {
        0
    };
    let tol1 = if k1 >= 2 { chip_tolerance as i128 } else { 0 };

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
    let slack_pair = (k0 - 1) + (k1 - 1);
    for &s in w_seats {
        let in0 = (subsets[0] & (1u32 << s)) != 0;
        let in1 = (subsets[1] & (1u32 << s)) != 0;
        let seat_tol = (if in0 { tol0 } else { 0 }) + (if in1 { tol1 } else { 0 });
        let coeff = (if in0 { k1 } else { 0 }) - (if in1 { k0 } else { 0 });
        let cst = if in1 { k0 * total_net } else { 0 };
        let col_s = collected[s] as i128;
        let slack = (if in0 { k0 - 1 } else { 0 }) * k1 + (if in1 { k1 - 1 } else { 0 }) * k0;
        let min_rhs = (col_s - seat_tol) * denom - slack.max(slack_pair);
        let max_rhs = (col_s + seat_tol) * denom + slack.max(slack_pair);
        if !intersect_linear(&mut n0_min, &mut n0_max, coeff, cst, min_rhs, max_rhs) {
            return false;
        }

        let ex0 = explicit[s][0] as i128;
        if ex0 > 0 {
            if !in0 {
                return false;
            }
            let min_n0_ex = (ex0 - tol0) * k0 - (k0 - 1);
            if !intersect_linear(&mut n0_min, &mut n0_max, 1, 0, min_n0_ex, eff_g[0]) {
                return false;
            }
            if ex0 == col_s && !in1 {
                let max_n0_ex = (ex0 + tol0) * k0 + (k0 - 1);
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
            let min_n1_ex = (ex1 - tol1) * k1 - (k1 - 1);
            if !intersect_linear(&mut n0_min, &mut n0_max, -1, total_net, min_n1_ex, eff_g[1]) {
                return false;
            }
            if ex1 == col_s && !in0 {
                let max_n1_ex = (ex1 + tol1) * k1 + (k1 - 1);
                if !intersect_linear(&mut n0_min, &mut n0_max, -1, total_net, min_n1_ex, max_n1_ex) {
                    return false;
                }
            }
        }
    }

    let total_col: i128 = w_seats.iter().map(|&s| collected[s] as i128).sum();
    let global_tol = if k0 >= 2 || k1 >= 2 || splash_dropped > 0 {
        (chip_tolerance as i128) * 2
    } else {
        0
    };
    (total_col - total_net).abs() <= global_tol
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
    if n_layers > 8 || w_seats.len() > 10 {
        let w_cols: Vec<Units> = w_seats.iter().map(|&s| collected[s]).collect();
        let explicit_split = explicit_cnt_per_layer.iter().any(|&c| c >= 2);
        let split = explicit_split
            || untagged_collects_indicate_split(
                layers,
                &w_cols,
                fees,
                splash_dropped,
                chip_tolerance,
            );
        return Ok(split);
    }

    let mut eff_g = [0i128; 8];
    let mut forced = [0u32; 8];
    let mut elig_w = [0u32; 8];
    let mut w_mask = 0u32;
    for &s in &w_seats {
        w_mask |= 1u32 << s;
    }
    let mut explicit = [[0 as Units; 8]; 32];
    for &(s, r, amt) in explicit_seat_layer {
        if amt > 0 {
            explicit[s][r] += amt;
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

    let mut cands_unsplit: [Vec<u32>; 8] = Default::default();
    let mut cands_all: [Vec<u32>; 8] = Default::default();
    for r in 0..n_layers {
        if eff_g[r] == 0 && elig_w[r] == 0 {
            cands_unsplit[r].push(0);
            cands_all[r].push(0);
            continue;
        }
        let ew = elig_w[r];
        let fc = forced[r];
        let mut sub = ew;
        while sub > 0 {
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
            sub = (sub - 1) & ew;
        }
        if cands_all[r].is_empty() {
            return Err(1);
        }
    }

    let fees_nn = fees.max(0) as i128;
    let total_gross: i128 = eff_g[..n_layers].iter().sum();
    let total_net: i128 = (total_gross - fees_nn).max(0);
    let mut l3_candidates: Vec<[i128; 8]> = Vec::new();
    if fees_nn > 0 && n_layers >= 3 {
        let mut prop = [0i128; 8];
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

        if let Some(decl) = declared {
            if let Some(mp) = decl.main_pot {
                if decl.side_pots.len() + 1 == n_layers {
                    let mut dec_vec = [0i128; 8];
                    dec_vec[0] = mp as i128;
                    for (idx, &sp) in decl.side_pots.iter().enumerate() {
                        dec_vec[idx + 1] = sp as i128;
                    }
                    let mut valid = true;
                    let mut dec_sum = 0i128;
                    let ct = chip_tolerance as i128;
                    for r in 0..n_layers {
                        let lo = (eff_g[r] - fees_nn).max(0) - ct;
                        let hi = eff_g[r] + ct;
                        if dec_vec[r] < lo || dec_vec[r] > hi {
                            valid = false;
                            break;
                        }
                        dec_sum += dec_vec[r];
                    }
                    if valid && (dec_sum - total_net).abs() <= (n_layers as i128) * ct {
                        l3_candidates.push(dec_vec);
                    }
                }
            }
        }
    }

    let check_subsets = |subsets: &[u32; 8]| -> bool {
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
            );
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
                chip_tolerance,
            );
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
            ) {
                return true;
            }
        }
        false
    };

    fn search_feasible(
        r: usize,
        n_layers: usize,
        union_mask: u32,
        w_mask: u32,
        elig_union_suffix: &[u32; 9],
        cands: &[Vec<u32>; 8],
        chosen: &mut [u32; 8],
        check_fn: &dyn Fn(&[u32; 8]) -> bool,
    ) -> bool {
        if (union_mask | elig_union_suffix[r]) != w_mask {
            return false;
        }
        if r == n_layers {
            return union_mask == w_mask && check_fn(chosen);
        }
        for &sub in &cands[r] {
            chosen[r] = sub;
            if search_feasible(
                r + 1,
                n_layers,
                union_mask | sub,
                w_mask,
                elig_union_suffix,
                cands,
                chosen,
                check_fn,
            ) {
                return true;
            }
        }
        false
    }

    let mut elig_suffix = [0u32; 9];
    for r in (0..n_layers).rev() {
        elig_suffix[r] = elig_suffix[r + 1] | elig_w[r];
    }

    let mut chosen = [0u32; 8];
    if search_feasible(
        0,
        n_layers,
        0,
        w_mask,
        &elig_suffix,
        &cands_unsplit,
        &mut chosen,
        &check_subsets,
    ) {
        return Ok(false);
    }
    if search_feasible(
        0,
        n_layers,
        0,
        w_mask,
        &elig_suffix,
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
}
