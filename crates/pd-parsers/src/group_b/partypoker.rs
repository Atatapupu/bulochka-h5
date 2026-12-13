//! PartyPoker hand history parser supporting SPINS (JackPot SNG), MTT, PKO, Cash, FastForward,
//! Texas Hold'em, and Omaha (PLO4/5/6).
//!
//! Verified quirks handled cleanly against real PartyPoker hand histories:
//! - Header `***** Hand History For Game <id> *****` (without `#`), no `#Game No` prefix;
//! - Tournament line 2: `40/80 Tourney Texas Holdem Game Table (NL) (SNG JackPot Tournament #424692901) (Buyin $0.92 + $0.08) - Fri Dec 04 15:45:05 EST 2026`;
//! - Separate `<nick> is all-In.` lines (including delayed lines right after `Dealt to` / another seat's fold when posted blind all-in);
//! - Uncalled bets omitted from action lines and included inside Summary `collected` (`balance X, bet Y, collected Z, lost W`);
//! - Summary double bracket `[ hole cards ] [ eval description -- board+cards ]`: only the FIRST `[ ... ]` is parsed;
//! - `<nick> could not respond in time.(disconnected)` ignored; pure `sits out` seats with zero actions dropped;
//! - Cash `$A/$B USD` & `$100 USD NL` formats, FastForward, and derived Cash rake.

use chrono::{NaiveDate, NaiveTime};
use pd_model::{
    parse_units, ActionKind, BoardSet, Card, GameFormat, HoleCards, QuarantineReason, RawEvent,
    RawParsedHand, RawSeat, Room, Street, Units,
};

use crate::group_a::ps_common::{contains_ascii_ci, merge_hole_cards, parse_tz_offset_secs_at, StreetProgression};
use crate::group_b::common::{detect_currency, detect_game_type, parse_cards_in_brackets, split_stack_bounty};
use crate::tournament_meta::{
    detect_tournament_format_canonical, extract_tournament_id_from_raw, parse_tournament_buyin,
};
use crate::RoomParser;

pub struct PartyPokerParser;

impl RoomParser for PartyPokerParser {
    fn room(&self) -> Room {
        Room::PartyPoker
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let mut iter = raw_hand
            .lines()
            .map(|l| l.trim_start_matches('\u{FEFF}').trim())
            .filter(|l| !l.is_empty());
        let Some(l0) = iter.next() else {
            return false;
        };
        if !l0.starts_with("*****") {
            return false;
        }
        if l0.starts_with("***** 888")
            || l0.starts_with("***** Cassava")
            || contains_ascii_ci(l0, b"888poker")
            || contains_ascii_ci(l0, b"pacific")
        {
            return false;
        }
        if l0.contains("Hand History For Game ") {
            return true;
        }
        if contains_ascii_ci(l0, b"hand history for game ") {
            if let Some(l1) = iter.next() {
                return contains_ascii_ci(l1, b"tourney")
                    || contains_ascii_ci(l1, b"game table")
                    || contains_ascii_ci(l1, b"nl texas")
                    || contains_ascii_ci(l1, b"pl omaha")
                    || contains_ascii_ci(l1, b"fl texas")
                    || contains_ascii_ci(l1, b"(buyin ");
            }
        }
        false
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        parse_partypoker_hand(raw_hand)
    }
}

fn clean_amount_token(raw: &str) -> &str {
    let s = raw.trim();
    if let Some(inner) = s.strip_prefix('(').and_then(|x| x.split(')').next()) {
        return inner.trim().split_whitespace().next().unwrap_or("");
    }
    if let Some(inner) = s.strip_prefix('[').and_then(|x| x.split(']').next()) {
        return inner.trim().split_whitespace().next().unwrap_or("");
    }
    s.split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ','))
}

fn parse_first_amount(after_verb: &str) -> Option<Units> {
    let t = clean_amount_token(after_verb);
    if t.is_empty() {
        return None;
    }
    parse_units(t)
}

fn parse_pp_month(tok: &str) -> Option<u32> {
    match tok.to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

/// Parse PartyPoker timestamp formats:
/// - `Fri Dec 04 15:45:05 EST 2026`
/// - `Tuesday, January 16, 14:10:06 EST 2024`
/// - `Tuesday, January 16, 2024 14:10:06 EST`
pub(crate) fn parse_partypoker_timestamp(line2: &str) -> i64 {
    let tail = line2.rsplit(" - ").next().unwrap_or(line2).trim();
    let cleaned = tail.replace(',', " ");
    let toks: Vec<&str> = cleaned.split_whitespace().collect();
    if toks.len() < 4 {
        return 0;
    }

    let mut month: Option<u32> = None;
    let mut day: Option<u32> = None;
    let mut time_hms: Option<(u32, u32, u32)> = None;
    let mut year: Option<i32> = None;
    let mut tz_opt: Option<&str> = None;

    for (i, &tok) in toks.iter().enumerate() {
        if month.is_none() {
            if let Some(m) = parse_pp_month(tok) {
                month = Some(m);
                if let Some(&next) = toks.get(i + 1) {
                    if let Ok(d) = next.parse::<u32>() {
                        if (1..=31).contains(&d) {
                            day = Some(d);
                        }
                    }
                }
                continue;
            }
        }
        if time_hms.is_none() && tok.contains(':') {
            let mut tp = tok.split(':');
            if let (Some(hs), Some(ms)) = (tp.next(), tp.next()) {
                if let (Ok(h), Ok(mi)) = (hs.parse::<u32>(), ms.parse::<u32>()) {
                    let s = tp.next().and_then(|x| x.parse::<u32>().ok()).unwrap_or(0);
                    if h < 24 && mi < 60 && s < 60 {
                        time_hms = Some((h, mi, s));
                        continue;
                    }
                }
            }
        }
        if tok.len() == 4 && tok.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(y) = tok.parse::<i32>() {
                if (1995..=2100).contains(&y) {
                    year = Some(y);
                    continue;
                }
            }
        }
    }

    // Find TZ token if present (must be after month & not year/day/time/weekday)
    for &tok in &toks {
        if parse_pp_month(tok).is_some()
            || tok.contains(':')
            || tok.bytes().all(|b| b.is_ascii_digit())
        {
            continue;
        }
        if parse_tz_offset_secs_at(tok, year.unwrap_or(2024), month.unwrap_or(1), day.unwrap_or(1), time_hms.map(|x| x.0).unwrap_or(0)).is_some() {
            tz_opt = Some(tok);
            break;
        }
    }

    let (Some(y), Some(m), Some(d), Some((hh, mm, ss))) = (year, month, day, time_hms) else {
        return 0;
    };
    let Some(date) = NaiveDate::from_ymd_opt(y, m, d) else {
        return 0;
    };
    let Some(time) = NaiveTime::from_hms_opt(hh, mm, ss) else {
        return 0;
    };
    let naive_epoch = date.and_time(time).and_utc().timestamp();
    let tz_off = tz_opt
        .and_then(|tz| parse_tz_offset_secs_at(tz, y, m, d, hh))
        .unwrap_or(0);
    naive_epoch - tz_off
}

fn parse_first_bracket_cards(s: &str) -> Vec<Card> {
    let Some(open) = s.find('[') else {
        return Vec::new();
    };
    let after = &s[open + 1..];
    let Some(close) = after.find(']') else {
        return Vec::new();
    };
    let inside = &after[..close];
    // Hand evaluation block uses `--` (e.g. `[ two pairs, queens and fours -- Qc,Qh,7d,4d,4s ]`)
    if inside.contains("--") {
        return Vec::new();
    }
    let mut cards = Vec::new();
    for tok in inside.split(|c: char| c.is_whitespace() || c == ',') {
        if tok.is_empty() {
            continue;
        }
        let Some(c) = Card::parse(tok) else {
            return Vec::new();
        };
        cards.push(c);
    }
    cards
}

fn parse_partypoker_seat_line(line: &str) -> Option<(RawSeat, bool)> {
    let rest = line.strip_prefix("Seat ")?;
    let colon = rest.find(':')?;
    let seat_no = rest[..colon].trim().parse::<u8>().ok()?;
    if seat_no == 0 || seat_no >= 32 {
        return None;
    }
    let after_colon = &rest[colon + 1..];
    let close = after_colon.rfind(')')?;
    let open = after_colon[..close].rfind('(')?;
    let raw_name = after_colon[..open].trim();
    if raw_name.is_empty() {
        return None;
    }
    let inside = after_colon[open + 1..close].trim();
    let (stack_tok, bounty_part) = split_stack_bounty(inside);
    let stack_first = stack_tok.split_whitespace().next().unwrap_or(stack_tok);
    let starting_stack = parse_units(stack_first)?;

    let mut bounty: Units = 0;
    let mut saw_bounty = false;
    if let Some(b_part) = bounty_part {
        let blo = b_part.to_ascii_lowercase();
        if blo.contains("bounty") || blo.contains("ko") {
            saw_bounty = true;
            if let Some(bamt) = parse_first_amount(b_part.trim()) {
                bounty = bamt;
            }
        }
    }

    let tail_lo = after_colon[close + 1..].to_ascii_lowercase();
    let is_sitting_out = tail_lo.contains("sitting out") || tail_lo.contains("sits out");
    Some((
        RawSeat {
            seat_no,
            player_name: raw_name.to_string(),
            starting_stack,
            bounty,
            hole_cards: HoleCards::EMPTY,
            is_hero: false,
            is_sitting_out,
            showed_hand: false,
            mucked_hand: false,
        },
        saw_bounty,
    ))
}

fn match_actor_prefix<'a>(line: &'a str, names_desc: &[(usize, String)]) -> Option<(usize, &'a str)> {
    for (idx, name) in names_desc {
        if let Some(after) = line.strip_prefix(name.as_str()) {
            if after.is_empty()
                || after.starts_with(char::is_whitespace)
                || after.starts_with(':')
            {
                return Some((*idx, after));
            }
        }
    }
    None
}

fn parse_pp_street_line(line: &str) -> Option<(Street, Vec<Card>)> {
    if line.starts_with("** Dealing Flop") {
        Some((Street::Flop, parse_cards_in_brackets(line)))
    } else if line.starts_with("** Dealing Turn") {
        Some((Street::Turn, parse_cards_in_brackets(line)))
    } else if line.starts_with("** Dealing River") {
        Some((Street::River, parse_cards_in_brackets(line)))
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn flush_uncalled(
    street: Street,
    seats: &[RawSeat],
    folded: &[bool],
    street_put: &mut [Units],
    rem_stacks: &mut [Units],
    uncalled_by_seat: &mut [Units],
    total_returned: &mut Units,
    events: &mut Vec<RawEvent>,
) {
    if !street.is_betting_street() || street_put.is_empty() {
        return;
    }
    let mut max1: Units = 0;
    let mut max1_idx: Option<usize> = None;
    let mut max2: Units = 0;
    for (i, &b) in street_put.iter().enumerate() {
        let live_pot_eligible = !folded[i] || b > 0;
        if !live_pot_eligible {
            continue;
        }
        if b > max1 {
            max2 = max1;
            max1 = b;
            max1_idx = Some(i);
        } else if b > max2 {
            max2 = b;
        }
    }
    if let Some(idx) = max1_idx {
        let excess = max1 - max2;
        if excess > 0 && !folded[idx] {
            street_put[idx] -= excess;
            rem_stacks[idx] += excess;
            uncalled_by_seat[idx] += excess;
            *total_returned += excess;
            events.push(RawEvent::simple(
                seats[idx].seat_no,
                street,
                ActionKind::UncalledReturn,
                excess,
            ));
        }
    }
}

fn parse_partypoker_hand(raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
    let lines: Vec<&str> = raw_hand
        .lines()
        .map(|l| l.trim_end_matches('\r').trim_start_matches('\u{FEFF}'))
        .collect();
    if lines.len() < 3 {
        return Err(QuarantineReason::ParseError("party hand too short".into()));
    }

    let mut idx = 0usize;
    while idx < lines.len() && lines[idx].trim().is_empty() {
        idx += 1;
    }
    if idx >= lines.len() {
        return Err(QuarantineReason::ParseError("empty party hand".into()));
    }
    let header1 = lines[idx].trim();
    idx += 1;

    // Line 1: `***** Hand History For Game 17964170574227ukmkx6b45o *****`
    let room_hand_id = header1
        .find("Hand History For Game ")
        .map(|pos| &header1[pos + "Hand History For Game ".len()..])
        .or_else(|| {
            if let Some(p) = header1.to_ascii_lowercase().find("hand history for game ") {
                Some(&header1[p + "hand history for game ".len()..])
            } else {
                None
            }
        })
        .and_then(|rest| rest.split(|c: char| c.is_whitespace() || c == '*').next())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| QuarantineReason::ParseError(format!("invalid party header1: {header1}")))?
        .to_string();

    while idx < lines.len() && lines[idx].trim().is_empty() {
        idx += 1;
    }
    if idx >= lines.len() {
        return Err(QuarantineReason::ParseError("missing party header line 2".into()));
    }
    let header2 = lines[idx].trim();
    idx += 1;

    let info_part = header2.rsplit_once(" - ").map(|(a, _)| a).unwrap_or(header2);
    let timestamp_utc = parse_partypoker_timestamp(header2);

    let is_tournament = contains_ascii_ci(info_part, b"tourney")
        || contains_ascii_ci(info_part, b"tournament")
        || contains_ascii_ci(info_part, b"sng")
        || contains_ascii_ci(info_part, b"spins")
        || contains_ascii_ci(info_part, b"(buyin ");
    let is_fast_fold = contains_ascii_ci(info_part, b"fastforward")
        || contains_ascii_ci(info_part, b"fast forward");
    let game_type = detect_game_type(info_part);

    let mut sb_units: Units = 0;
    let mut bb_units: Units = 0;
    if let Some(first_tok) = info_part.split_whitespace().next() {
        if let Some((sb_s, bb_s)) = first_tok.split_once('/') {
            if let (Some(sb), Some(bb)) = (parse_units(sb_s), parse_units(bb_s)) {
                sb_units = sb;
                bb_units = bb;
            }
        }
    }

    let mut tournament_id = if is_tournament {
        extract_tournament_id_from_raw(Room::PartyPoker, raw_hand)
    } else {
        None
    };

    let mut table_name = String::new();
    let mut table_max: u8 = 0;
    let mut button_seat: u8 = 0;

    // Parse Table / Total players lines before Seat lines
    while idx < lines.len() {
        let l = lines[idx].trim();
        if l.is_empty() {
            idx += 1;
            continue;
        }
        if l.starts_with("Seat ") {
            break;
        }
        if l.starts_with("Table ") {
            if let Some(btn_pos) = l.rfind("Seat ") {
                let after_seat = &l[btn_pos + 5..];
                let digits: String = after_seat
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(b) = digits.parse::<u8>() {
                    button_seat = b;
                }
            }
            let body = l.trim_start_matches("Table ").trim();
            table_name = body
                .split(" -- ")
                .next()
                .unwrap_or(body)
                .trim_end_matches("(Real Money)")
                .trim()
                .to_string();
            if is_tournament && tournament_id.is_none() {
                if let Some(after_p) = body.strip_prefix('(') {
                    if let Some(close) = after_p.find(')') {
                        let cand = after_p[..close].trim();
                        if !cand.is_empty() && cand.bytes().all(|b| b.is_ascii_digit()) {
                            tournament_id = Some(cand.to_string());
                        }
                    }
                }
            }
            idx += 1;
            continue;
        }
        if l.starts_with("Total number of players") {
            if let Some((_, rhs)) = l.split_once(':') {
                if let Some((_, max_s)) = rhs.split_once('/') {
                    if let Ok(m) = max_s.trim().parse::<u8>() {
                        table_max = m;
                    }
                }
            }
            idx += 1;
            continue;
        }
        if l.starts_with("** Dealing ") || l.contains(" posts ") {
            break;
        }
        idx += 1;
    }

    // Parse Seats
    let mut seats: Vec<RawSeat> = Vec::new();
    let mut saw_bounty_in_seats = false;
    while idx < lines.len() {
        let l = lines[idx].trim();
        if l.is_empty() {
            idx += 1;
            continue;
        }
        if !l.starts_with("Seat ") {
            break;
        }
        if let Some((s, had_b)) = parse_partypoker_seat_line(l) {
            if had_b {
                saw_bounty_in_seats = true;
            }
            seats.push(s);
        }
        idx += 1;
    }

    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    let n = seats.len();
    let mut names_desc: Vec<(usize, String)> = seats
        .iter()
        .enumerate()
        .map(|(i, s)| (i, s.player_name.clone()))
        .collect();
    names_desc.sort_by(|a, b| b.1.len().cmp(&a.1.len()));

    let mut rem_stacks: Vec<Units> = seats.iter().map(|s| s.starting_stack).collect();
    let mut street_put: Vec<Units> = vec![0; n];
    let mut put: Vec<Units> = vec![0; n];
    let mut max_bet: Units = 0;
    let mut folded: Vec<bool> = vec![false; n];
    let mut allin: Vec<bool> = vec![false; n];
    let mut uncalled_by_seat: Vec<Units> = vec![0; n];
    let mut total_returned: Units = 0;
    let mut seat_had_activity: Vec<bool> = vec![false; n];
    let mut last_ev_idx_by_seat: Vec<Option<usize>> = vec![None; n];

    let mut events: Vec<RawEvent> = Vec::new();
    let mut boards = BoardSet::EMPTY;
    let mut street_prog = StreetProgression::default();
    let mut current_street = Street::Preflop;
    let mut in_summary = false;

    let mut ante_units: Units = 0;
    let mut rake_units: Units = 0;
    let mut body_collects: Vec<(usize, Units)> = Vec::new();
    let mut summary_collects: Vec<(usize, Units)> = Vec::new();

    for &raw_l in &lines[idx..] {
        let line = raw_l.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("** Summary **") {
            flush_uncalled(
                current_street,
                &seats,
                &folded,
                &mut street_put,
                &mut rem_stacks,
                &mut uncalled_by_seat,
                &mut total_returned,
                &mut events,
            );
            in_summary = true;
            continue;
        }
        if line == "** Dealing down cards **" {
            street_prog.on_hole_cards()?;
            current_street = Street::Preflop;
            continue;
        }
        if let Some((st, cards)) = parse_pp_street_line(line) {
            flush_uncalled(
                current_street,
                &seats,
                &folded,
                &mut street_put,
                &mut rem_stacks,
                &mut uncalled_by_seat,
                &mut total_returned,
                &mut events,
            );
            street_put.fill(0);
            max_bet = 0;
            street_prog.apply_street_board(0, st, &cards, &mut boards)?;
            current_street = st;
            continue;
        }

        if in_summary {
            if line.starts_with("Board:") || line.starts_with("Board [") {
                if boards.lens[0] == 0 {
                    let cards = parse_cards_in_brackets(line);
                    if !cards.is_empty() {
                        boards.set_board(0, &cards);
                    }
                }
                continue;
            }
            if line.starts_with("Main Pot:") || line.starts_with("Side Pot") {
                // Cash summary can contain `Rake X` on a pipe/segment if ever emitted
                for seg in line.split('|') {
                    let p = seg.trim();
                    if let Some(rk_rest) = p.strip_prefix("Rake ") {
                        if let Some(rk) = parse_first_amount(rk_rest) {
                            rake_units = rk;
                        }
                    }
                }
                continue;
            }
            if let Some((sidx, after_actor)) = match_actor_prefix(line, &names_desc) {
                let tail = after_actor.trim();
                let hole = parse_first_bracket_cards(tail);
                if !hole.is_empty() {
                    merge_hole_cards(&mut seats[sidx].hole_cards, HoleCards::from_slice(&hole));
                    seats[sidx].showed_hand = true;
                }
                let text_before_brackets = tail.split('[').next().unwrap_or(tail);
                if let Some(pos) = text_before_brackets.find("collected ") {
                    if let Some(amt) = parse_first_amount(&text_before_brackets[pos + "collected ".len()..]) {
                        if amt > 0 {
                            seat_had_activity[sidx] = true;
                            summary_collects.push((sidx, amt));
                        }
                    }
                }
            }
            continue;
        }

        // Pre-summary body lines
        if line.starts_with("Creating Main Pot") || line.starts_with("Creating Side Pot") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("Dealt to ") {
            if let Some(open) = rest.rfind('[') {
                let nick = rest[..open].trim();
                let cards = parse_cards_in_brackets(&rest[open..]);
                if !cards.is_empty() {
                    if let Some(sidx) = seats.iter().position(|s| s.player_name == nick) {
                        merge_hole_cards(&mut seats[sidx].hole_cards, HoleCards::from_slice(&cards));
                        seats[sidx].is_hero = true;
                        seat_had_activity[sidx] = true;
                    }
                }
            }
            continue;
        }

        let Some((sidx, raw_after)) = match_actor_prefix(line, &names_desc) else {
            continue;
        };
        let rest = raw_after.trim_start().trim_start_matches(':').trim();
        let sno = seats[sidx].seat_no;

        if rest.starts_with("could not respond")
            || rest.starts_with("joined ")
            || rest.starts_with("left ")
            || rest.starts_with("has ")
            || rest.starts_with("is sitting out")
        {
            continue;
        }
        if rest.eq_ignore_ascii_case("is all-In.") || rest.eq_ignore_ascii_case("is all-In") {
            allin[sidx] = true;
            if let Some(ev_i) = last_ev_idx_by_seat[sidx] {
                if !matches!(events[ev_i].action, ActionKind::Fold | ActionKind::Check) {
                    events[ev_i].is_allin_marked = true;
                }
            }
            continue;
        }

        if let Some(after) = rest.strip_prefix("posts ante ") {
            if let Some(amt) = parse_first_amount(after) {
                let add = amt.min(rem_stacks[sidx]);
                if add > 0 {
                    rem_stacks[sidx] -= add;
                    put[sidx] += add;
                    if ante_units == 0 {
                        ante_units = add;
                    }
                    seat_had_activity[sidx] = true;
                    let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostAnte, add);
                    if rem_stacks[sidx] == 0 {
                        ev.is_allin_marked = true;
                        allin[sidx] = true;
                    }
                    last_ev_idx_by_seat[sidx] = Some(events.len());
                    events.push(ev);
                }
            }
        } else if let Some(after) = rest.strip_prefix("posts small blind ") {
            if let Some(amt) = parse_first_amount(after) {
                if sb_units == 0 {
                    sb_units = amt;
                }
                let add = amt.min(rem_stacks[sidx]);
                rem_stacks[sidx] -= add;
                street_put[sidx] += add;
                put[sidx] += add;
                max_bet = max_bet.max(street_put[sidx]);
                seat_had_activity[sidx] = true;
                let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostSb, add);
                if rem_stacks[sidx] == 0 {
                    ev.is_allin_marked = true;
                    allin[sidx] = true;
                }
                last_ev_idx_by_seat[sidx] = Some(events.len());
                events.push(ev);
            }
        } else if let Some(after) = rest
            .strip_prefix("posts big blind + dead ")
            .or_else(|| rest.strip_prefix("posts small & big blinds "))
        {
            if let Some(total) = parse_first_amount(after) {
                let live_bb = if bb_units > 0 { bb_units.min(total) } else { total };
                let dead = (total - live_bb).max(0);
                if dead > 0 {
                    let add_d = dead.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add_d;
                    put[sidx] += add_d;
                    if add_d > 0 {
                        events.push(RawEvent::simple(sno, Street::Preflop, ActionKind::PostDead, add_d));
                    }
                }
                let add_b = live_bb.min(rem_stacks[sidx]);
                rem_stacks[sidx] -= add_b;
                street_put[sidx] += add_b;
                put[sidx] += add_b;
                max_bet = max_bet.max(street_put[sidx]);
                seat_had_activity[sidx] = true;
                let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostBb, add_b);
                if rem_stacks[sidx] == 0 {
                    ev.is_allin_marked = true;
                    allin[sidx] = true;
                }
                last_ev_idx_by_seat[sidx] = Some(events.len());
                events.push(ev);
            }
        } else if let Some(after) = rest.strip_prefix("posts big blind ") {
            if let Some(amt) = parse_first_amount(after) {
                if bb_units == 0 {
                    bb_units = amt;
                }
                let add = amt.min(rem_stacks[sidx]);
                rem_stacks[sidx] -= add;
                street_put[sidx] += add;
                put[sidx] += add;
                max_bet = max_bet.max(street_put[sidx]);
                seat_had_activity[sidx] = true;
                let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostBb, add);
                if rem_stacks[sidx] == 0 {
                    ev.is_allin_marked = true;
                    allin[sidx] = true;
                }
                last_ev_idx_by_seat[sidx] = Some(events.len());
                events.push(ev);
            }
        } else if let Some(after) = rest.strip_prefix("posts dead blind ") {
            if let Some(amt) = parse_first_amount(after) {
                let add = amt.min(rem_stacks[sidx]);
                if add > 0 {
                    rem_stacks[sidx] -= add;
                    put[sidx] += add;
                    seat_had_activity[sidx] = true;
                    events.push(RawEvent::simple(sno, Street::Preflop, ActionKind::PostDead, add));
                }
            }
        } else if rest.starts_with("folds") {
            folded[sidx] = true;
            seat_had_activity[sidx] = true;
            last_ev_idx_by_seat[sidx] = Some(events.len());
            events.push(RawEvent::simple(sno, current_street, ActionKind::Fold, 0));
        } else if rest.starts_with("checks") {
            seat_had_activity[sidx] = true;
            last_ev_idx_by_seat[sidx] = Some(events.len());
            events.push(RawEvent::simple(sno, current_street, ActionKind::Check, 0));
        } else if let Some(after) = rest.strip_prefix("calls ") {
            if let Some(amt) = parse_first_amount(after) {
                let add = amt.min(rem_stacks[sidx]);
                rem_stacks[sidx] -= add;
                street_put[sidx] += add;
                put[sidx] += add;
                max_bet = max_bet.max(street_put[sidx]);
                seat_had_activity[sidx] = true;
                let mut ev = RawEvent::simple(sno, current_street, ActionKind::Call, add);
                if rem_stacks[sidx] == 0 {
                    ev.is_allin_marked = true;
                    allin[sidx] = true;
                }
                last_ev_idx_by_seat[sidx] = Some(events.len());
                events.push(ev);
            }
        } else if let Some(after) = rest.strip_prefix("bets ") {
            if let Some(amt) = parse_first_amount(after) {
                let add = amt.min(rem_stacks[sidx]);
                rem_stacks[sidx] -= add;
                street_put[sidx] += add;
                put[sidx] += add;
                max_bet = max_bet.max(street_put[sidx]);
                seat_had_activity[sidx] = true;
                let mut ev = RawEvent::simple(sno, current_street, ActionKind::Bet, add);
                if rem_stacks[sidx] == 0 {
                    ev.is_allin_marked = true;
                    allin[sidx] = true;
                }
                last_ev_idx_by_seat[sidx] = Some(events.len());
                events.push(ev);
            }
        } else if let Some(after) = rest.strip_prefix("raises ") {
            let target_opt = if let Some((_, to_part)) = after.split_once(" to ") {
                parse_first_amount(to_part)
            } else {
                parse_first_amount(after).map(|a| {
                    if a > street_put[sidx] && a >= max_bet {
                        a
                    } else {
                        max_bet + a
                    }
                })
            };
            if let Some(target) = target_opt {
                let desired_add = (target - street_put[sidx]).max(0);
                let add = desired_add.min(rem_stacks[sidx]);
                rem_stacks[sidx] -= add;
                street_put[sidx] += add;
                put[sidx] += add;
                max_bet = max_bet.max(street_put[sidx]);
                seat_had_activity[sidx] = true;
                let mut ev =
                    RawEvent::simple(sno, current_street, ActionKind::Raise, street_put[sidx]);
                ev.is_raise_to = true;
                if rem_stacks[sidx] == 0 {
                    ev.is_allin_marked = true;
                    allin[sidx] = true;
                }
                last_ev_idx_by_seat[sidx] = Some(events.len());
                events.push(ev);
            }
        } else if let Some(after) = rest.strip_prefix("shows ") {
            let cards = parse_first_bracket_cards(after);
            if !cards.is_empty() {
                merge_hole_cards(&mut seats[sidx].hole_cards, HoleCards::from_slice(&cards));
            }
            seats[sidx].showed_hand = true;
            seat_had_activity[sidx] = true;
            events.push(RawEvent::simple(sno, Street::Showdown, ActionKind::Show, 0));
        } else if rest.starts_with("doesn't show") || rest.starts_with("does not show") || rest.starts_with("did not show") || rest.starts_with("mucks") {
            let cards = parse_first_bracket_cards(rest);
            if !cards.is_empty() {
                merge_hole_cards(&mut seats[sidx].hole_cards, HoleCards::from_slice(&cards));
            }
            seats[sidx].mucked_hand = true;
            seat_had_activity[sidx] = true;
            events.push(RawEvent::simple(sno, Street::Showdown, ActionKind::Muck, 0));
        } else if let Some(after) = rest
            .strip_prefix("wins ")
            .or_else(|| rest.strip_prefix("collected "))
        {
            if let Some(amt) = parse_first_amount(after) {
                if amt > 0 {
                    seat_had_activity[sidx] = true;
                    body_collects.push((sidx, amt));
                }
            }
        }
    }

    // Fallback when no `** Summary **` was reached
    if !in_summary {
        flush_uncalled(
            current_street,
            &seats,
            &folded,
            &mut street_put,
            &mut rem_stacks,
            &mut uncalled_by_seat,
            &mut total_returned,
            &mut events,
        );
    }

    let used_summary_collects = body_collects.is_empty();
    let mut collected_list = if used_summary_collects {
        summary_collects
    } else {
        body_collects
    };

    // Deduct per-seat uncalled bet included in PartyPoker Summary `collected`
    let total_put: Units = put.iter().sum();
    let net_pot = total_put - total_returned;
    let total_col_raw: Units = collected_list.iter().map(|(_, a)| *a).sum();
    if total_returned > 0 && used_summary_collects && !collected_list.is_empty() {
        let mut seat_collect_totals = vec![0i64; n];
        for (idx_s, amt) in &collected_list {
            seat_collect_totals[*idx_s] += *amt;
        }
        let max_deductible_by_seat: Units = (0..n)
            .map(|i| uncalled_by_seat[i].min(seat_collect_totals[i]))
            .sum();
        let after_deduct = total_col_raw - max_deductible_by_seat;
        let should_deduct = if is_tournament {
            total_col_raw > net_pot
        } else {
            let implied_rake = net_pot - after_deduct;
            total_col_raw > net_pot || (implied_rake >= 0 && implied_rake * 10 <= net_pot)
        };
        if should_deduct {
            for i in 0..n {
                let mut rest = uncalled_by_seat[i];
                if rest <= 0 {
                    continue;
                }
                for c in collected_list.iter_mut().rev() {
                    if rest <= 0 {
                        break;
                    }
                    if c.0 == i && c.1 > 0 {
                        let d = rest.min(c.1);
                        c.1 -= d;
                        rest -= d;
                    }
                }
            }
        }
    }

    let mut total_col_final: Units = 0;
    for (idx_s, amt) in collected_list {
        if amt > 0 {
            total_col_final += amt;
            events.push(RawEvent::simple(
                seats[idx_s].seat_no,
                Street::Showdown,
                ActionKind::Collect,
                amt,
            ));
        }
    }

    // Cash rake inference when PartyPoker Cash Summary didn't print explicit `Rake X`
    if !is_tournament && rake_units == 0 && total_col_final < net_pot {
        let diff = net_pot - total_col_final;
        if diff > 0 && (diff * 5 <= net_pot || (bb_units > 0 && diff <= 4 * bb_units && diff * 3 <= net_pot)) {
            rake_units = diff;
        }
    }

    // Drop inactive sitting-out seats (e.g. `sits out` in MTT with zero posts/actions)
    let active_seats: Vec<RawSeat> = seats
        .into_iter()
        .enumerate()
        .filter(|(i, _)| seat_had_activity[*i])
        .map(|(_, mut s)| {
            s.is_sitting_out = false;
            s
        })
        .collect();
    if active_seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    if bb_units == 0 {
        return Err(QuarantineReason::InvalidBigBlind);
    }
    if sb_units == 0 {
        sb_units = bb_units / 2;
    }

    let currency = detect_currency(info_part, is_tournament);
    let (format, buyin_cents, bounty_pool_cents, buyin_currency, buyin_known) = if is_tournament {
        // PartyPoker writes `(Buyin $0.92 + $0.08)` AFTER `Texas Holdem`, which `parse_tournament_buyin`
        // would otherwise truncate at `" Holdem"`; extract the explicit `(Buyin ...)` slice first.
        let lower_info = info_part.to_ascii_lowercase();
        let pb = if let Some(bpos) = lower_info.find("(buyin ") {
            let after = &info_part[bpos + "(buyin ".len()..];
            let end = after.find(')').unwrap_or(after.len());
            parse_tournament_buyin(&after[..end])
        } else {
            parse_tournament_buyin(info_part)
        };
        let fmt = detect_tournament_format_canonical(
            Room::PartyPoker,
            info_part,
            &table_name,
            saw_bounty_in_seats,
            pb.bounty_pool_cents,
        );
        (fmt, pb.buyin_cents, pb.bounty_pool_cents, pb.currency, pb.known)
    } else if is_fast_fold || contains_ascii_ci(&table_name, b"fastforward") {
        (GameFormat::SnapZoom, 0, 0, currency, false)
    } else {
        (GameFormat::Cash, 0, 0, currency, false)
    };

    if table_max == 0 {
        table_max = active_seats
            .iter()
            .map(|s| s.seat_no)
            .max()
            .unwrap_or(active_seats.len() as u8)
            .max(active_seats.len() as u8);
    }

    Ok(RawParsedHand {
        room: Room::PartyPoker,
        room_hand_id,
        tournament_id,
        table_name,
        game_type,
        format,
        currency,
        table_max,
        button_seat,
        timestamp_utc,
        sb_units,
        bb_units,
        ante_units,
        straddle_units: 0,
        rake_units,
        jackpot_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: None,
        buyin_cents,
        bounty_pool_cents,
        buyin_currency,
        buyin_known,
        tournament_level: 0,
        seats: active_seats,
        events,
        boards,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        raw_text: raw_hand.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pp_timestamp_variants() {
        // EST is UTC-5: 15:45:05 EST == 20:45:05 UTC
        let ts1 = parse_partypoker_timestamp("40/80 Tourney Texas Holdem - Fri Dec 04 15:45:05 EST 2026");
        assert_eq!(ts1, 1796417105);
        let ts2 = parse_partypoker_timestamp("$0.50/$1 USD NL Texas Hold'em - Tuesday, January 16, 14:10:06 EST 2024");
        assert!(ts2 > 1705000000);
    }
}
