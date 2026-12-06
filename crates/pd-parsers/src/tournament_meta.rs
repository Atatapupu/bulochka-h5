//! Canonical tournament buy-in, currency, and format classification shared across all parsers
//! and the in-place `.pddb` header migration (`Database::backfill_hand_headers`).

use std::borrow::Cow;

use pd_model::{hand_flags, parse_units, Currency, GameFormat, HandRec, Room};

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
        "CNY" | "RMB" | "JPY" | "¥" => Currency::Cny,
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
    if s.contains('¥') {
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
    let up = s.to_ascii_uppercase();
    if up.contains("R$") {
        return Some(Currency::Brl);
    }
    if up.contains("CA$") || up.contains("C$") {
        return Some(Currency::Cad);
    }
    if s.contains('$') {
        return Some(Currency::Usd);
    }
    None
}

fn detect_iso_currency(s: &str) -> Option<Currency> {
    let up = s.to_ascii_uppercase();
    if up.contains("USDT") || up.contains("CPCC") {
        Some(Currency::Usdt)
    } else if has_word_ci(&up, "CNY") || has_word_ci(&up, "RMB") || has_word_ci(&up, "JPY") {
        Some(Currency::Cny)
    } else if has_word_ci(&up, "EUR") {
        Some(Currency::Eur)
    } else if has_word_ci(&up, "GBP") {
        Some(Currency::Gbp)
    } else if has_word_ci(&up, "RUB") || has_word_ci(&up, "RUR") {
        Some(Currency::Rub)
    } else if has_word_ci(&up, "BRL") {
        Some(Currency::Brl)
    } else if has_word_ci(&up, "CAD") {
        Some(Currency::Cad)
    } else if has_word_ci(&up, "USD") {
        Some(Currency::Usd)
    } else {
        None
    }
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
fn token_has_currency_marker(tok: &str) -> bool {
    let lo = tok.to_ascii_lowercase();
    tok.contains('$')
        || tok.contains('€')
        || tok.contains('£')
        || tok.contains('¥')
        || tok.contains('₮')
        || tok.contains('₽')
        || lo == "usd"
        || lo == "eur"
        || lo == "gbp"
        || lo == "cny"
        || lo == "rmb"
        || lo == "jpy"
        || lo == "cad"
        || lo == "brl"
        || lo == "rub"
        || lo == "usdt"
        || lo == "cpcc"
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
            .find(|c| !c.is_ascii_whitespace() && **c != b'-' && **c != b':')
            .is_some_and(|c| c.is_ascii_digit());
        before && after
    })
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
        && clean.to_ascii_lowercase().ends_with('x')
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

fn clean_amount_token(tok: &str) -> &str {
    tok.trim_matches(|c: char| matches!(c, ',' | ')' | '(' | '[' | ']' | ':' | '"' | '\''))
}

fn parse_additive_sequence(
    toks: &[&str],
    default_cur: Currency,
    allow_bare_numbers: bool,
) -> Option<ParsedBuyin> {
    // 1. Check glued tokens containing '+' (`$4.90+$4.90+$1.20`, `9€+9€+2€`, `10+1`)
    for (idx, &raw_tok) in toks.iter().enumerate() {
        let clean = clean_amount_token(raw_tok);
        if !clean.contains('+') || clean.starts_with('+') || clean.ends_with('+') {
            continue;
        }
        let parts_str: Vec<&str> = clean.split('+').collect();
        if !(parts_str.len() == 2 || parts_str.len() == 3) {
            continue;
        }
        let next_is_iso = toks
            .get(idx + 1)
            .and_then(|t| detect_iso_currency(clean_amount_token(t)))
            .is_some();
        let has_cur = parts_str.iter().any(|p| token_has_currency_marker(p)) || next_is_iso;
        if !has_cur && !allow_bare_numbers {
            continue;
        }
        let parsed: Vec<i64> = parts_str
            .iter()
            .filter_map(|p| parse_units(p).map(|u| u / 100))
            .collect();
        if parsed.len() == parts_str.len() && parsed.iter().all(|&v| v >= 0) {
            let sum: i64 = parsed.iter().sum();
            let bounty = if parsed.len() == 3 {
                if parsed[0] == parsed[2] && parsed[1] < parsed[0] {
                    parsed[2]
                } else {
                    parsed[1]
                }
            } else {
                0
            };
            let iso = toks
                .get(idx + 1)
                .and_then(|t| detect_iso_currency(clean_amount_token(t)));
            let sym = parts_str.iter().find_map(|p| detect_symbol_currency(p));
            let cur = resolve_buyin_currency(iso, sym, default_cur);
            return Some(ParsedBuyin {
                buyin_cents: sum as i32,
                bounty_pool_cents: bounty as i32,
                currency: if cur == Currency::Chips && default_cur == Currency::Chips {
                    if has_cur {
                        Currency::Usd
                    } else {
                        Currency::Chips
                    }
                } else {
                    cur
                },
                known: true,
            });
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
            let next_is_iso = toks
                .get(end + 1)
                .and_then(|t| detect_iso_currency(clean_amount_token(t)))
                .is_some();
            let has_cur = parts_str.iter().any(|p| token_has_currency_marker(p)) || next_is_iso;
            if has_cur || allow_bare_numbers {
                let parsed: Vec<i64> = parts_str
                    .iter()
                    .filter_map(|p| parse_units(p).map(|u| u / 100))
                    .collect();
                if parsed.len() == parts_str.len() && parsed.iter().all(|&v| v >= 0) {
                    let sum: i64 = parsed.iter().sum();
                    let bounty = if parsed.len() == 3 {
                        if parsed[0] == parsed[2] && parsed[1] < parsed[0] {
                            parsed[2]
                        } else {
                            parsed[1]
                        }
                    } else {
                        0
                    };
                    let iso = toks
                        .get(end + 1)
                        .and_then(|t| detect_iso_currency(clean_amount_token(t)));
                    let sym = parts_str.iter().find_map(|p| detect_symbol_currency(p));
                    let cur = resolve_buyin_currency(iso, sym, default_cur);
                    return Some(ParsedBuyin {
                        buyin_cents: sum as i32,
                        bounty_pool_cents: bounty as i32,
                        currency: cur,
                        known: true,
                    });
                }
            }
        }
        i += 1;
    }

    None
}

fn parse_single_amount(
    toks: &[&str],
    default_cur: Currency,
    allow_bare_numbers: bool,
) -> Option<ParsedBuyin> {
    for (idx, &raw_tok) in toks.iter().enumerate() {
        if idx > 0 && toks[idx - 1].eq_ignore_ascii_case("to") {
            continue;
        }
        if idx > 0 && is_multiplier_token(toks[idx - 1]) {
            continue;
        }
        let clean = clean_amount_token(raw_tok);
        if clean.is_empty() || clean.starts_with('+') || clean.starts_with('#') {
            continue;
        }
        if clean.ends_with('K')
            || clean.ends_with('k')
            || clean.ends_with('M')
            || clean.ends_with('m')
        {
            // Reject `$250K`, `$10M`, `$1.5M` guarantee tokens
            let prefix = &clean[..clean.len() - 1];
            if prefix.chars().any(|c| c.is_ascii_digit()) {
                continue;
            }
        }
        if let Some(&next) = toks.get(idx + 1) {
            if is_prize_qualifier_token(next) {
                continue;
            }
        }

        let sym_cur = detect_symbol_currency(clean);
        let next_iso = toks
            .get(idx + 1)
            .and_then(|t| detect_iso_currency(clean_amount_token(t)));
        if sym_cur.is_none() && next_iso.is_none() && !allow_bare_numbers {
            continue;
        }
        // Avoid catching raw title numbers (`12-M:`, `108` without currency unless `allow_bare_numbers`)
        if let Some(u) = parse_units(clean) {
            if u >= 0 {
                let cents = (u / 100) as i32;
                let cur = resolve_buyin_currency(next_iso, sym_cur, default_cur);
                if cents == 0 && sym_cur.is_none() && !allow_bare_numbers {
                    continue;
                }
                return Some(ParsedBuyin {
                    buyin_cents: cents,
                    bounty_pool_cents: 0,
                    currency: cur,
                    known: true,
                });
            }
        }
    }
    None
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
    let trimmed = trim_title_at_game_or_level(norm.as_ref());
    if trimmed.is_empty() {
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
    if lo.contains("freeroll")
        || lo.contains("flipout")
        || lo.contains("cash drop")
        || has_word_ci(&lo, "step 0")
        || lo.contains("step0")
    {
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
    let (candidate_slice, is_satellite_target) = split_before_satellite_target(trimmed);
    let toks: Vec<&str> = candidate_slice.split_whitespace().collect();

    if let Some(mut res) = parse_additive_sequence(&toks, header_cur, allow_bare_numbers) {
        if res.currency == Currency::Chips && default_cur != Currency::Chips {
            res.currency = default_cur;
        }
        return res;
    }
    if let Some(mut res) = parse_single_amount(&toks, header_cur, allow_bare_numbers) {
        if res.currency == Currency::Chips && default_cur != Currency::Chips {
            res.currency = default_cur;
        }
        return res;
    }

    // Check explicit `$0` / `0€` when not covered above
    if !is_satellite_target {
        let all_toks: Vec<&str> = trimmed.split_whitespace().collect();
        if let Some(res) = parse_single_amount(&all_toks, header_cur, allow_bare_numbers) {
            return res;
        }
    }

    ParsedBuyin::UNKNOWN
}

/// Canonical SharkScope-verified tournament format classifier across all 12 rooms.
/// Precedence prevents satellites to PKO events, `Bounty BLASTOFF`, `Mystery Battle Royale`,
/// `Showdown [Mystery Bounty]`, `Heater`, `Friday Night Fight`, etc. from being misbucketed.
pub fn detect_tournament_format_canonical(
    _room: Room,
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
        || lo.contains("cash drop")
    {
        return GameFormat::Flipout;
    }

    // 2. Battle Royale (#BR prefix or explicit Battle Royale)
    if id_prefix == "BR" || lo.contains("battle royale") {
        return GameFormat::BattleRoyale;
    }

    // 3. Satellites / Step / MEGA to ... (must run BEFORE PKO/Mystery so `MEGA to $525 Bounty Hunters` is Satellite!)
    if lo.contains("satellite")
        || lo.contains("mega to ")
        || lo.contains("mega step")
        || lo.contains("step to ")
        || lo.contains("sat to ")
        || lo.contains("sat_to")
        || lo.contains("express: step")
        || has_step_digit(&lo)
        || lo.contains("sub-sat")
        || lo.contains("qualifier")
        || title.contains("Сателлит")
        || title.contains("сателлит")
        || title.contains("Степ ")
        || title.contains("степ ")
    {
        return GameFormat::Satellite;
    }

    // 4. Spin & Gold / BLAST / Expresso / Twister (NOTE: `Bounty BLASTOFF` is PKO, NOT BlastSpin!)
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
        || (!is_blastoff && has_word_ci(&lo, "blast"))
    {
        return GameFormat::BlastSpin;
    }

    let is_explicit_nlh_code = lo.contains("-nlh:")
        || (has_word_ci(&lo, "nlh") && !lo.contains("bounty") && !lo.contains("mystery"));

    // 5. Mystery Bounty (including GG brands stripped by H2N3 converters + SharkScope-verified Snowdown/Showdown rules)
    let is_showdown_pko_exception = lo.contains("thursday snowdown")
        || lo.contains("mini sunday showdown")
        || (lo.contains("saturday showdown") && !lo.contains("mini saturday showdown"));
    if id_prefix == "MB"
        || lo.contains("mystery")
        || title.contains("Мистери")
        || title.contains("мистери")
        || lo.contains("wonderbox")
        || lo.contains("golden vault")
        || lo.contains("secret ko")
        || ((lo.contains("showdown") || lo.contains("snowdown"))
            && !is_explicit_nlh_code
            && !is_showdown_pko_exception)
    {
        return GameFormat::MysteryBounty;
    }

    // 6. PKO / Knockout / Bounty + proven GG PKO brands verified against 854 SharkScope records
    if has_seat_bounty
        || bounty_pool_cents > 0
        || lo.contains("bounty")
        || lo.contains("bounties")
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
                    let clean = rest
                        .split(" - Table")
                        .next()
                        .unwrap_or(rest)
                        .split_once(' ')
                        .map(|(_, r)| r)
                        .unwrap_or(rest)
                        .trim();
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
                let clean = after
                    .split_once(',')
                    .map(|(_, r)| trim_title_at_game_or_level(r))
                    .unwrap_or_else(|| trim_title_at_game_or_level(after));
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
                if let Some((_, rhs)) = after.split_once(',') {
                    let clean = trim_title_at_game_or_level(rhs);
                    if !clean.is_empty() {
                        return Some(normalize_currency_mojibake(clean).into_owned());
                    }
                }
            }
            None
        }
        Room::GGPoker => {
            if let Some(tpos) = first_line.find("Tournament #") {
                let after = &first_line[tpos + "Tournament #".len()..];
                let clean = if let Some((_, rhs)) = after.split_once(',') {
                    trim_title_at_game_or_level(rhs)
                } else {
                    after
                        .split_once(' ')
                        .map(|(_, rhs)| trim_title_at_game_or_level(rhs))
                        .unwrap_or("")
                };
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
                let clean = if let Some((_, rhs)) = after.split_once(',') {
                    trim_title_at_game_or_level(rhs)
                } else {
                    after
                        .split_once(' ')
                        .map(|(_, rhs)| trim_title_at_game_or_level(rhs))
                        .unwrap_or("")
                };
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
        .any(|l| l.starts_with("Seat ") && l.to_ascii_lowercase().contains("bounty"));

    let (mut new_fmt, mut pb): (GameFormat, ParsedBuyin) = if room == Room::IPoker && trimmed.starts_with('<')
    {
        let header_slice = &trimmed[..trimmed.len().min(2048)];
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
        let xml_cur = currency_from_code(&extract_tag("currency"));
        let tcur = if xml_cur == Currency::Chips {
            currency_from_code(&extract_tag("tournamentcurrency"))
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
                    &line0[tpos + "Tournament #".len()..]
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
                let pb = parse_tournament_buyin(rest);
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
                    let after_t = &line0[tpos + "Tournament #".len()..];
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
                        let after_t = &line0[tpos + "Tournament #".len()..];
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
                let slice = after_t.split_once(',').map(|(_, r)| r).unwrap_or(after_t);
                let pb = parse_tournament_buyin(slice);
                let fmt = detect_tournament_format_canonical(
                    room,
                    slice,
                    "",
                    has_seat_bounty,
                    pb.bounty_pool_cents,
                );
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
        } else if room == Room::PokerStars
            && new_fmt == GameFormat::Mtt
            && matches!(
                existing_fmt,
                GameFormat::Pko
                    | GameFormat::Satellite
                    | GameFormat::BattleRoyale
                    | GameFormat::BlastSpin
            )
        {
            new_fmt = existing_fmt;
        }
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
    }
}
