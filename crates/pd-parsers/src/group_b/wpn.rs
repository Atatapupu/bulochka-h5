use crate::group_a::ps_common::StreetProgression;
use crate::group_b::common::{
    deduct_proportionally, default_sentinel_stack, detect_currency, detect_game_type,
    extract_summary_won_amount, infer_uncalled_if_needed, match_player_prefix,
    parse_blinds_paren, parse_button_seat, parse_cards_in_brackets, parse_level,
    parse_ps_like_hand, parse_table_max, parse_timestamp_utc, table_has_prefix, PsLikeOptions,
};
use crate::tournament_meta::{
    detect_tournament_format_canonical, parse_tournament_buyin, ParsedBuyin,
};
use crate::RoomParser;
use pd_model::{
    parse_units, ActionKind, BoardSet, GameFormat, HoleCards, QuarantineReason, RawEvent,
    RawParsedHand, RawSeat, Room, Street, Units,
};
use std::collections::{HashMap, HashSet};

/// WPN (Winning Poker Network) parser supporting:
/// - Native WPN Cash (`Hand #... - Holdem (No Limit) - $2/$4 - ...`)
/// - Native WPN MTT (`Game Hand #... - Tournament #... - Holdem(No Limit) - Level ...`)
/// - H2N4 (`Winning Poker Network Hand #...`) & H2N3 (`PokerStars Hand #...` + `Table 'WPN_...'`)
///
/// Key WPN invariants handled cleanly:
/// 1. Gross vs Net `collected`/`won` auto-verified against `total_put_in - total_returned - rake`
///    and rake deducted proportionally when WPN reports gross payouts.
/// 2. Omitted passive preflop folds synthesized in clockwise acting order with `synthesized = true`.
/// 3. `collected` synthesized from Summary when absent from action section.
/// 4. Empty nicks (`Seat 5:  ($1000)` -> `"__EMPTY_SEAT_5"`), trailing spaces in nicks,
///    `will be allowed to play`, `raises X to Y`, fractional chips, mined negative/clipped stacks.
pub struct WpnParser;

impl RoomParser for WpnParser {
    fn room(&self) -> Room {
        Room::Wpn
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let first = match raw_hand.trim_start_matches('\u{feff}').lines().find(|l| !l.trim().is_empty()) {
            Some(l) => l.trim(),
            None => return false,
        };
        if first.starts_with("Winning Poker Network Hand #")
            || first.starts_with("Game Hand #")
        {
            return true;
        }
        // Native WPN Cash: `Hand #2589292762 - Holdem (No Limit) - ...` or `Hand #... - Omaha...`
        if first.starts_with("Hand #")
            && first.contains(" - ")
            && (first.contains("Holdem") || first.contains("Hold'em") || first.contains("Omaha"))
        {
            return true;
        }
        // H2N3 / PlanetConverter converted WPN
        if (first.starts_with("PokerStars Hand #")
            || first.starts_with("PokerStars Game #")
            || first.starts_with("Poker Hand #"))
            && table_has_prefix(raw_hand, "WPN_")
        {
            return true;
        }
        false
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        let trimmed = raw_hand.trim_start_matches('\u{feff}');
        let first = trimmed
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(str::trim)
            .ok_or_else(|| QuarantineReason::ParseError("empty WPN hand".into()))?;

        // Delegate H2N4 / H2N3 PS-formatted WPN hands to shared PS-like parser
        if first.starts_with("Winning Poker Network Hand #")
            || first.starts_with("PokerStars Hand #")
            || first.starts_with("PokerStars Game #")
            || first.starts_with("Poker Hand #")
        {
            return parse_ps_like_hand(trimmed, Room::Wpn, PsLikeOptions::default());
        }

        parse_native_wpn(trimmed)
    }
}

fn parse_native_wpn(raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
    let lines: Vec<&str> = raw_hand
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    let header_idx = lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .ok_or_else(|| QuarantineReason::ParseError("empty WPN hand".into()))?;
    let header = lines[header_idx].trim();

    // Hand ID: `Game Hand #1426066302 - ...` or `Hand #2589292762 - ...`
    let hand_id = extract_wpn_hash_id(header, "Hand #")
        .ok_or_else(|| QuarantineReason::ParseError(format!("missing WPN Hand #: {header}")))?;

    let tournament_id = extract_wpn_hash_id(header, "Tournament #");
    let is_tournament = tournament_id.is_some();
    let pb = if is_tournament {
        parse_tournament_buyin(header)
    } else {
        ParsedBuyin::UNKNOWN
    };

    let game_type = detect_game_type(header);
    let currency = detect_currency(header, is_tournament);

    // Blinds: MTT has `Level 12 (3500.00/7000.00)- 2022/...`, Cash has `- $2.00/$4.00 - 2025/...`
    let (sb_units, bb_units, mut ante_units) = if let Some(b) = parse_blinds_paren(header) {
        b
    } else {
        parse_wpn_cash_blinds(header).ok_or(QuarantineReason::InvalidBigBlind)?
    };

    let tournament_level = if let Some(pos) = header.find("Level ") {
        let tok = header[pos + 6..]
            .split(|c: char| c.is_whitespace() || c == '(')
            .next()
            .unwrap_or("");
        parse_level(tok)
    } else {
        0
    };

    let timestamp_utc = parse_timestamp_utc(header);
    if timestamp_utc <= 0 {
        return Err(QuarantineReason::ParseError(format!(
            "wpn: unparseable or missing timestamp in `{header}`"
        )));
    }

    // Parse table line & seat lines
    let mut table_name = String::new();
    let mut table_max: u8 = 0;
    let mut button_seat: u8 = 0;
    let mut seats: Vec<RawSeat> = Vec::new();
    let mut seat_map: HashMap<String, usize> = HashMap::new(); // normalized trimmed name -> idx
    let mut names_desc: Vec<(String, u8)> = Vec::new();
    let mut body_start = header_idx + 1;
    let mut saw_table = false;

    for (idx, &raw_line) in lines.iter().enumerate().skip(header_idx + 1) {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if !saw_table && line.contains("-max") && line.contains("Seat #") {
            saw_table = true;
            table_max = parse_table_max(line).unwrap_or(0);
            button_seat = parse_button_seat(line).unwrap_or(0);
            if let Some(after_t) = line.strip_prefix("Table '") {
                if let Some(end_q) = after_t.find('\'') {
                    table_name = after_t[..end_q].to_string();
                }
            } else if let Some(mpos) = line.find("-max") {
                // `<TableName> 6-max Seat #1 is the button`
                let prefix = line[..mpos].trim_end();
                let tn = prefix
                    .trim_end_matches(|c: char| c.is_ascii_digit())
                    .trim();
                table_name = tn.to_string();
            }
            body_start = idx + 1;
            continue;
        }
        if line.starts_with("Seat ") {
            // Skip seats without stacks (`will be allowed to play after the button`, etc.)
            if line.contains("will be allowed to play") || !line.contains('(') {
                body_start = idx + 1;
                continue;
            }
            if let Some(seat) = parse_wpn_seat_line(line) {
                let sidx = seats.len();
                let sno = seat.seat_no;
                let sname = seat.player_name.clone();
                // Handle rare duplicate nick at same table in mined WPN hands by keeping unique key
                seat_map.entry(sname.clone()).or_insert(sidx);
                names_desc.push((sname, sno));
                seats.push(seat);
            }
            body_start = idx + 1;
            continue;
        }
        // First non-seat line starts action/post body
        body_start = idx;
        break;
    }

    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    // Disambiguate rare mined WPN ghost duplicate nicks (same player listed on two seats,
    // e.g. Seat 3 passive ghost + Seat 7 real button in 2022 KingsHands mining):
    // if a nick appears on >1 seat, drop any copy that never appears in `*** SUMMARY ***`!
    {
        let mut name_counts: HashMap<String, usize> = HashMap::new();
        for s in &seats {
            *name_counts.entry(s.player_name.clone()).or_insert(0) += 1;
        }
        if name_counts.values().any(|&c| c > 1) {
            let mut summary_seat_nos: HashSet<u8> = HashSet::new();
            let mut after_sum = false;
            for &raw_line in &lines[body_start..] {
                let l = raw_line.trim();
                if l.starts_with("*** SUMMARY ***") {
                    after_sum = true;
                    continue;
                }
                if after_sum {
                    if let Some(rest) = l.strip_prefix("Seat ") {
                        if let Some(colon) = rest.find(':') {
                            if let Ok(sno) = rest[..colon].trim().parse::<u8>() {
                                summary_seat_nos.insert(sno);
                            }
                        }
                    }
                }
            }
            if !summary_seat_nos.is_empty() {
                seats.retain(|s| {
                    name_counts.get(&s.player_name).copied().unwrap_or(0) <= 1
                        || summary_seat_nos.contains(&s.seat_no)
                        || s.seat_no == button_seat
                });
                seat_map.clear();
                names_desc.clear();
                for (sidx, s) in seats.iter().enumerate() {
                    seat_map.entry(s.player_name.clone()).or_insert(sidx);
                    names_desc.push((s.player_name.clone(), s.seat_no));
                }
            }
        }
    }

    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }
    if table_max == 0 {
        table_max = seats.len() as u8;
    }

    // Sort longest name first for prefix matching
    names_desc.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

    // Track per-seat participation & raw events
    let mut events: Vec<RawEvent> = Vec::new();
    let mut boards = BoardSet::EMPTY;
    let mut street_prog = StreetProgression::default();
    let mut current_street = Street::Preflop;
    let mut showdown_board_idx: u8 = 0;
    let mut in_summary = false;
    let mut is_rit = false;
    let mut rake_units: Units = 0;
    let mut last_pot_state_rake: Units = 0;
    let mut jackpot_units: Units = 0;
    let mut total_pot_reported: Option<Units> = None;
    let mut has_action_collect = false;
    let mut summary_collects: Vec<(u8, Units)> = Vec::new();
    let mut summary_seat_nos: HashSet<u8> = HashSet::new();
    let mut seat_had_activity = vec![false; seats.len()];
    let mut saw_flop_seats: HashSet<u8> = HashSet::new();
    let mut blank_seat_no: Option<u8> = seats
        .iter()
        .find(|s| s.player_name.starts_with("__EMPTY_SEAT_"))
        .map(|s| s.seat_no);

    for &raw_line in &lines[body_start..] {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        // Capture WPN per-pot rake from `Main pot $X | Rake $Y` and `Side pot(n) $X | Rake $Y`
        // (WPN/KingsHands Summary `Rake` can be corrupted on side-pot hands while Showdown pot lines are exact!)
        if line.starts_with("Main pot ") {
            last_pot_state_rake = extract_wpn_pot_line_rake(line);
            continue;
        }
        if line.starts_with("Side pot") {
            last_pot_state_rake += extract_wpn_pot_line_rake(line);
            continue;
        }

        if line.starts_with("*** SUMMARY ***") {
            in_summary = true;
            continue;
        }

        if in_summary {
            parse_wpn_summary_line(
                line,
                &mut seats,
                &mut boards,
                &mut is_rit,
                &mut total_pot_reported,
                &mut rake_units,
                &mut jackpot_units,
                &mut summary_collects,
                &mut summary_seat_nos,
                &mut seat_had_activity,
            );
            continue;
        }

        if line.starts_with("*** ") {
            if line.starts_with("*** HOLE CARDS ***") {
                street_prog.on_hole_cards()?;
                current_street = Street::Preflop;
            } else if line.starts_with("*** FIRST SHOW DOWN ***")
                || line.starts_with("*** FIRST SHOWDOWN ***")
                || line.starts_with("*** SHOW DOWN 1 ***")
            {
                street_prog.on_showdown(0)?;
                current_street = Street::Showdown;
                showdown_board_idx = 0;
                is_rit = true;
            } else if line.starts_with("*** SECOND SHOW DOWN ***")
                || line.starts_with("*** SECOND SHOWDOWN ***")
                || line.starts_with("*** SHOW DOWN 2 ***")
            {
                street_prog.on_showdown(1)?;
                current_street = Street::Showdown;
                showdown_board_idx = 1;
                is_rit = true;
            } else if line.starts_with("*** SHOW DOWN ***") || line.starts_with("*** SHOWDOWN ***") {
                street_prog.on_showdown(0)?;
                current_street = Street::Showdown;
                showdown_board_idx = 0;
            } else if line.starts_with("*** RUN IT TWICE ***") {
                is_rit = true;
            } else if line.starts_with("*** FIRST FLOP ***") || line.starts_with("*** FLOP 1 ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::Flop, &cards, &mut boards)?;
                current_street = Street::Flop;
            } else if line.starts_with("*** SECOND FLOP ***") || line.starts_with("*** FLOP 2 ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(1, Street::Flop, &cards, &mut boards)?;
            } else if line.starts_with("*** FLOP ***") {
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::Flop, &cards, &mut boards)?;
                current_street = Street::Flop;
            } else if line.starts_with("*** FIRST TURN ***") || line.starts_with("*** TURN 1 ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::Turn, &cards, &mut boards)?;
                current_street = Street::Turn;
            } else if line.starts_with("*** SECOND TURN ***") || line.starts_with("*** TURN 2 ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(1, Street::Turn, &cards, &mut boards)?;
            } else if line.starts_with("*** TURN ***") {
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::Turn, &cards, &mut boards)?;
                current_street = Street::Turn;
            } else if line.starts_with("*** FIRST RIVER ***") || line.starts_with("*** RIVER 1 ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::River, &cards, &mut boards)?;
                current_street = Street::River;
            } else if line.starts_with("*** SECOND RIVER ***") || line.starts_with("*** RIVER 2 ***") {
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

        // `Dealt to <nick> [cards]`
        if let Some(rest) = line.strip_prefix("Dealt to ") {
            if let Some(open) = rest.rfind('[') {
                let nick = rest[..open].trim();
                let cards = parse_cards_in_brackets(&rest[open..]);
                if !cards.is_empty() {
                    if let Some(&sidx) = seat_map.get(nick) {
                        seats[sidx].hole_cards = HoleCards::from_slice(&cards);
                        seats[sidx].is_hero = true;
                        seat_had_activity[sidx] = true;
                    }
                }
            }
            continue;
        }

        // `Uncalled bet ($X) returned to <nick>`
        if let Some(rest) = line.strip_prefix("Uncalled bet (") {
            if let Some(close) = rest.find(") returned to ") {
                if let Some(amt) = parse_units(&rest[..close]) {
                    let nick = rest[close + 14..].trim();
                    let sno_opt = seat_map
                        .get(nick)
                        .map(|&idx| seats[idx].seat_no)
                        .or_else(|| if nick.is_empty() { blank_seat_no } else { None });
                    if let Some(sno) = sno_opt {
                        if let Some(sidx) = seats.iter().position(|s| s.seat_no == sno) {
                            seat_had_activity[sidx] = true;
                        }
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

        // Match player action line (longest name first, or blank-nick action starting with verb)
        let matched = match_player_prefix(line, &names_desc).or_else(|| {
            // Check raw_line with leading space for blank nick (` posts ...`, ` folds`, etc.)
            if let Some(bsno) = blank_seat_no {
                let trimmed_l = raw_line.trim_start();
                if starts_with_wpn_verb(trimmed_l) {
                    return Some((bsno, trimmed_l));
                }
            }
            None
        });

        let Some((sno, rest_after_name)) = matched else {
            continue;
        };
        let rest = rest_after_name.trim_start().trim_start_matches(':').trim();
        let sidx = match seats.iter().position(|s| s.seat_no == sno) {
            Some(i) => i,
            None => continue,
        };

        if let Some(ev_list) = parse_wpn_action(
            sno,
            current_street,
            rest,
            sb_units,
            bb_units,
            is_rit,
            showdown_board_idx,
            &mut ante_units,
            &mut has_action_collect,
            &mut seats[sidx],
        ) {
            if !ev_list.is_empty() {
                seat_had_activity[sidx] = true;
                if matches!(current_street, Street::Flop | Street::Turn | Street::River) {
                    saw_flop_seats.insert(sno);
                }
            }
            events.extend(ev_list);
        }
    }

    // Drop inactive sitting-out seats AND passive seats absent from populated `*** SUMMARY ***`
    // (WPN Cash omits sitting-out seats from `*** SUMMARY ***`, while keeping passive preflop folders).
    let has_summary_seats = !summary_seat_nos.is_empty();
    let mut keep_seats = Vec::with_capacity(seats.len());
    for (i, mut s) in seats.into_iter().enumerate() {
        if !seat_had_activity[i]
            && (s.is_sitting_out || (has_summary_seats && !summary_seat_nos.contains(&s.seat_no)))
        {
            continue;
        }
        if s.is_sitting_out && seat_had_activity[i] {
            s.is_sitting_out = false;
        }
        let _ = &mut blank_seat_no;
        keep_seats.push(s);
    }
    let mut seats = keep_seats;
    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    // Synthesize `Collect` from Summary if action zone had none
    if !has_action_collect {
        for (sno, amt) in summary_collects {
            if amt > 0 {
                events.push(RawEvent::simple(
                    sno,
                    Street::Showdown,
                    ActionKind::Collect,
                    amt,
                ));
            }
        }
    }

    // Mark blind/ante posts that exhausted a seat's known starting stack when no later decision occurred
    // (must run BEFORE `synthesize_wpn_omitted_folds` so all-in-on-post shortstacks are never folded!)
    mark_wpn_allin_on_posts(&seats, &mut events);

    // Synthesize omitted passive preflop folds in clockwise acting order (`synthesized = true`)
    synthesize_wpn_omitted_folds(&seats, button_seat, &saw_flop_seats, &mut events);

    // Repair mined negative / slightly clipped stacks (e.g. KingsHands `$-1.99` or `$0.49` posting `$0.50`)
    repair_wpn_mined_stacks(
        &mut seats,
        &events,
        bb_units,
        boards.lens[0].max(boards.lens[1]),
    );

    // Enforce WPN Gross-vs-Net rake reconciliation & prefer exact showdown per-pot rake sum
    // when Summary `Rake` was corrupted on side-pot hands.
    let needs_missing_uncalled = reconcile_wpn_gross_collects(
        &seats,
        &mut events,
        &mut rake_units,
        last_pot_state_rake,
        jackpot_units,
        bb_units,
        is_tournament,
    );
    if needs_missing_uncalled {
        infer_uncalled_if_needed(
            &seats,
            &mut events,
            rake_units + jackpot_units,
            bb_units,
        );
    }

    let format = if is_tournament {
        detect_tournament_format_canonical(
            Room::Wpn,
            header,
            "",
            seats.iter().any(|s| s.bounty > 0),
            pb.bounty_pool_cents,
        )
    } else {
        GameFormat::Cash
    };

    Ok(RawParsedHand {
        room: Room::Wpn,
        room_hand_id: hand_id,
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
        buyin_cents: pb.buyin_cents,
        bounty_pool_cents: pb.bounty_pool_cents,
        buyin_currency: pb.currency,
        buyin_known: pb.known,
        tournament_level,
        rake_units,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units,
        cashout_fee_units: 0,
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

fn extract_wpn_hash_id(s: &str, marker: &str) -> Option<String> {
    let pos = s.find(marker)?;
    let rest = &s[pos + marker.len()..];
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .unwrap_or(rest.len());
    let id = &rest[..end];
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

fn parse_wpn_cash_blinds(header: &str) -> Option<(Units, Units, Units)> {
    // `Hand #2589292762 - Holdem (No Limit) - $2.00/$4.00 - 2025/10/31 21:00:23 UTC`
    for seg in header.split(" - ") {
        let s = seg.trim();
        if s.contains('/') && !s.contains("202") && !s.contains("201") {
            let parts: Vec<&str> = s.split('/').collect();
            if parts.len() == 2 {
                if let (Some(sb), Some(bb)) = (parse_units(parts[0]), parse_units(parts[1])) {
                    if bb > 0 {
                        return Some((sb, bb, 0));
                    }
                }
            }
        }
    }
    None
}

fn parse_wpn_seat_line(line: &str) -> Option<RawSeat> {
    let rest = line.strip_prefix("Seat ")?;
    let colon = rest.find(':')?;
    let seat_no = rest[..colon].trim().parse::<u8>().ok()?;
    let after_colon = &rest[colon + 1..];
    // Find last `(...)` containing stack (before optional `is sitting out`)
    let open = after_colon.rfind('(')?;
    let close = after_colon[open + 1..].find(')')? + open + 1;
    let stack_str = after_colon[open + 1..close]
        .trim()
        .trim_end_matches("in chips")
        .trim();
    let starting_stack = parse_units(stack_str)?;
    let raw_name = after_colon[..open].trim();
    let player_name = if raw_name.is_empty() {
        format!("__EMPTY_SEAT_{seat_no}")
    } else {
        raw_name.to_string()
    };
    let tail_lo = after_colon[close + 1..].to_ascii_lowercase();
    let is_sitting_out = tail_lo.contains("is sitting out") || tail_lo.contains("sitting out");
    Some(RawSeat {
        seat_no,
        player_name,
        starting_stack,
        bounty: 0,
        hole_cards: HoleCards::EMPTY,
        is_hero: false,
        is_sitting_out,
        showed_hand: false,
        mucked_hand: false,
    })
}

fn starts_with_wpn_verb(s: &str) -> bool {
    s.starts_with("posts ")
        || s.starts_with("folds")
        || s.starts_with("checks")
        || s.starts_with("calls ")
        || s.starts_with("bets ")
        || s.starts_with("raises ")
        || s.starts_with("shows ")
        || s.starts_with("mucks")
        || s.starts_with("collected ")
}

#[allow(clippy::too_many_arguments)]
fn parse_wpn_action(
    sno: u8,
    street: Street,
    rest: &str,
    sb_units: Units,
    bb_units: Units,
    is_rit: bool,
    showdown_board_idx: u8,
    ante_units: &mut Units,
    has_action_collect: &mut bool,
    seat: &mut RawSeat,
) -> Option<Vec<RawEvent>> {
    let lower = rest.to_ascii_lowercase();
    let is_allin = lower.contains("all-in")
        || lower.contains("allin")
        || lower.contains("reached the");
    let clean = if let Some(pos) = lower
        .find("and is all-in")
        .or_else(|| lower.find("(all-in)"))
        .or_else(|| lower.find("(allin)"))
    {
        rest[..pos].trim()
    } else {
        rest.trim()
    };

    if clean == "does not show" || clean.starts_with("does not show") {
        return Some(Vec::new());
    }
    if clean.starts_with("sits out") || clean.starts_with("waits for") {
        seat.is_sitting_out = true;
        return Some(Vec::new());
    }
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
    if let Some(after) = clean.strip_prefix("calls ") {
        let amt = parse_units(after.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Call, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean.strip_prefix("bets ") {
        let amt = parse_units(after.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Bet, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean.strip_prefix("raises ") {
        if let Some(to_pos) = after.find(" to ") {
            let to_amt = parse_units(after[to_pos + 4..].split_whitespace().next()?)?;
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
        let amt = parse_units(after.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Raise, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean
        .strip_prefix("posts ante ")
        .or_else(|| clean.strip_prefix("posts the ante "))
    {
        let amt = parse_units(after.split_whitespace().next()?)?;
        if amt > 0 && *ante_units == 0 {
            *ante_units = amt;
        }
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostAnte, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean
        .strip_prefix("posts the small blind ")
        .or_else(|| clean.strip_prefix("posts small blind "))
    {
        let amt = parse_units(after.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostSb, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean
        .strip_prefix("posts the big blind ")
        .or_else(|| clean.strip_prefix("posts big blind "))
    {
        let amt = parse_units(after.split_whitespace().next()?)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostBb, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean.strip_prefix("posts dead ") {
        let amt = parse_units(after.split_whitespace().next()?)?;
        // WPN/KingsHands logs missed SB+BB post as `posts dead $1.50` ($0.50 dead + $1.00 live BB!)
        if amt > bb_units && sb_units > 0 && amt == bb_units + sb_units {
            return Some(vec![
                RawEvent::simple(sno, Street::Preflop, ActionKind::PostDead, sb_units),
                RawEvent {
                    actor_seat: sno,
                    street: Street::Preflop,
                    action: ActionKind::PostBb,
                    amount: bb_units,
                    is_raise_to: false,
                    is_allin_marked: is_allin,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
            ]);
        }
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostDead, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    // Bare `nick posts $X` (dead blind / live post out of turn)
    if let Some(after) = clean.strip_prefix("posts ") {
        let amt = parse_units(after.split_whitespace().next()?)?;
        if amt > bb_units && sb_units > 0 && amt == bb_units + sb_units {
            return Some(vec![
                RawEvent::simple(sno, Street::Preflop, ActionKind::PostDead, sb_units),
                RawEvent {
                    actor_seat: sno,
                    street: Street::Preflop,
                    action: ActionKind::PostBb,
                    amount: bb_units,
                    is_raise_to: false,
                    is_allin_marked: is_allin,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
            ]);
        }
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostBb, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if clean.starts_with("shows [") {
        // `shows [Ah Kd] (a combo of some cards [...])` -> take FIRST bracket only!
        if let Some(open) = clean.find('[') {
            if let Some(close) = clean[open + 1..].find(']') {
                let cards = parse_cards_in_brackets(&clean[open..=open + 1 + close]);
                if !cards.is_empty() && seat.hole_cards.is_empty() {
                    seat.hole_cards = HoleCards::from_slice(&cards);
                }
            }
        }
        seat.showed_hand = true;
        let show_street = if *has_action_collect {
            Street::Showdown
        } else {
            street
        };
        return Some(vec![RawEvent::simple(sno, show_street, ActionKind::Show, 0)]);
    }
    if clean.starts_with("mucks") {
        seat.mucked_hand = true;
        let show_street = if *has_action_collect {
            Street::Showdown
        } else {
            street
        };
        return Some(vec![RawEvent::simple(sno, show_street, ActionKind::Muck, 0)]);
    }
    if let Some(after) = clean.strip_prefix("collected ") {
        let amt = parse_units(after.split_whitespace().next()?)?;
        *has_action_collect = true;
        let after_lo = after.to_ascii_lowercase();
        let is_side_pot = after_lo.contains("side pot");
        let board_idx = if after_lo.contains("board 3")
            || (is_rit && !is_side_pot && (after_lo.contains("pot-3") || after_lo.contains("pot 3")))
        {
            2
        } else if after_lo.contains("board 2")
            || (is_rit && !is_side_pot && (after_lo.contains("pot-2") || after_lo.contains("pot 2")))
        {
            1
        } else {
            showdown_board_idx
        };
        let mut ev = RawEvent::simple(sno, Street::Showdown, ActionKind::Collect, amt);
        ev.board_idx = board_idx;
        return Some(vec![ev]);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn parse_wpn_summary_line(
    line: &str,
    seats: &mut [RawSeat],
    boards: &mut BoardSet,
    is_rit: &mut bool,
    total_pot_reported: &mut Option<Units>,
    rake_units: &mut Units,
    jackpot_units: &mut Units,
    summary_collects: &mut Vec<(u8, Units)>,
    summary_seat_nos: &mut HashSet<u8>,
    seat_had_activity: &mut [bool],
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
            } else if let Some(rest) = p.strip_prefix("Jackpot ").or_else(|| p.strip_prefix("JP ")) {
                if let Some(tok) = rest.split_whitespace().next() {
                    if let Some(u) = parse_units(tok) {
                        *jackpot_units += u;
                    }
                }
            }
        }
        return;
    }

    if line.starts_with("Board 1 [") || line.starts_with("Board [") {
        if boards.lens[0] == 0 {
            let cards = parse_cards_in_brackets(line);
            if !cards.is_empty() {
                boards.set_board(0, &cards);
            }
        }
        return;
    }
    if line.starts_with("Board 2 [") {
        *is_rit = true;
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
                let tail_lo = tail.to_ascii_lowercase();
                if tail_lo.contains("sitting out") {
                    if let Some(seat) = seats.iter_mut().find(|s| s.seat_no == sno) {
                        seat.is_sitting_out = true;
                    }
                } else {
                    summary_seat_nos.insert(sno);
                }
                if let Some(spos) = tail.find(" showed [") {
                    let after = &tail[spos + 8..];
                    if let Some(close) = after.find(']') {
                        let cards = parse_cards_in_brackets(&after[..=close]);
                        if !cards.is_empty() {
                            if let Some((sidx, seat)) = seats.iter_mut().enumerate().find(|(_, s)| s.seat_no == sno) {
                                if seat.hole_cards.is_empty() {
                                    seat.hole_cards = HoleCards::from_slice(&cards);
                                }
                                seat.showed_hand = true;
                                seat_had_activity[sidx] = true;
                            }
                        }
                    }
                } else if let Some(mpos) = tail.find(" mucked [") {
                    let after = &tail[mpos + 8..];
                    if let Some(close) = after.find(']') {
                        let cards = parse_cards_in_brackets(&after[..=close]);
                        if let Some((sidx, seat)) = seats.iter_mut().enumerate().find(|(_, s)| s.seat_no == sno) {
                            if !cards.is_empty() && seat.hole_cards.is_empty() {
                                seat.hole_cards = HoleCards::from_slice(&cards);
                            }
                            seat.mucked_hand = true;
                            seat_had_activity[sidx] = true;
                        }
                    }
                } else if tail.contains(" mucked") {
                    if let Some((sidx, seat)) = seats.iter_mut().enumerate().find(|(_, s)| s.seat_no == sno) {
                        seat.mucked_hand = true;
                        seat_had_activity[sidx] = true;
                    }
                }
                // Handle WPN `did not show and won $X`, `did not showed and won $X`, `showed [...] and won $X`
                if let Some(amt) = extract_summary_won_amount(tail) {
                    if amt > 0 {
                        if let Some(sidx) = seats.iter().position(|s| s.seat_no == sno) {
                            seat_had_activity[sidx] = true;
                        }
                    }
                    summary_collects.push((sno, amt));
                }
            }
        }
    }
}

/// Mark blind/ante posts that exhausted a seat's known positive starting stack when that seat made
/// no subsequent betting decision (e.g. shortstack all-in on BB/ante without WPN printing `all-in`).
fn mark_wpn_allin_on_posts(seats: &[RawSeat], events: &mut [RawEvent]) {
    let n = seats.len();
    let mut seat_to_idx = [0xFFu8; 32];
    for (i, s) in seats.iter().enumerate() {
        if (s.seat_no as usize) < seat_to_idx.len() {
            seat_to_idx[s.seat_no as usize] = i as u8;
        }
    }
    let mut has_later_decision = vec![false; n];
    for ev in events.iter() {
        if ev.action.is_decision() {
            if let Some(&idx_u8) = seat_to_idx.get(ev.actor_seat as usize) {
                if idx_u8 != 0xFF {
                    has_later_decision[idx_u8 as usize] = true;
                }
            }
        }
    }
    let mut rem_stacks: Vec<Units> = seats.iter().map(|s| s.starting_stack).collect();
    for ev in events.iter_mut() {
        if !ev.action.is_post() {
            continue;
        }
        let Some(&idx_u8) = seat_to_idx.get(ev.actor_seat as usize) else {
            continue;
        };
        if idx_u8 == 0xFF {
            continue;
        }
        let idx = idx_u8 as usize;
        if seats[idx].starting_stack <= 0 || has_later_decision[idx] {
            continue;
        }
        let add = ev.amount.max(0).min(rem_stacks[idx].max(0));
        rem_stacks[idx] -= add;
        if rem_stacks[idx] <= 0 && add > 0 {
            ev.is_allin_marked = true;
        }
    }
}

/// Synthesize omitted passive preflop folds in clockwise acting order (`synthesized = true`).
fn synthesize_wpn_omitted_folds(
    seats: &[RawSeat],
    button_seat: u8,
    saw_flop_seats: &HashSet<u8>,
    events: &mut Vec<RawEvent>,
) {
    let n = seats.len();
    if n < 2 {
        return;
    }

    // Build clockwise seat_no ring sorted by seat_no
    let mut ring: Vec<u8> = seats.iter().map(|s| s.seat_no).collect();
    ring.sort_unstable();

    // Determine who acted, collected, showed, or went all-in on post
    let mut acted_preflop: HashSet<u8> = HashSet::new();
    let mut allin_on_post: HashSet<u8> = HashSet::new();
    let mut won_or_showed: HashSet<u8> = HashSet::new();
    let mut bb_seat: Option<u8> = None;

    for ev in events.iter() {
        if ev.street == Street::Preflop && ev.action.is_decision() {
            acted_preflop.insert(ev.actor_seat);
        }
        // First PostBb is the real big blind; later ones are live posts out of turn.
        if ev.action == ActionKind::PostBb && bb_seat.is_none() {
            bb_seat = Some(ev.actor_seat);
        }
        if ev.action.is_post() && ev.is_allin_marked {
            allin_on_post.insert(ev.actor_seat);
        }
        if matches!(ev.action, ActionKind::Collect | ActionKind::Show | ActionKind::Muck) {
            won_or_showed.insert(ev.actor_seat);
        }
    }

    // Identify passive omitted seats: seated, no preflop decision, didn't see flop, didn't win/show/muck, not all-in on post
    let mut omitted: HashSet<u8> = HashSet::new();
    for s in seats {
        let sno = s.seat_no;
        if !acted_preflop.contains(&sno)
            && !saw_flop_seats.contains(&sno)
            && !won_or_showed.contains(&sno)
            && !allin_on_post.contains(&sno)
            && !s.showed_hand
            && !s.mucked_hand
        {
            omitted.insert(sno);
        }
    }
    if omitted.is_empty() {
        return;
    }

    // Determine preflop clockwise acting order (starts right after BB; for HU starts at BTN/SB)
    let start_pos = if n == 2 {
        ring.iter()
            .position(|&s| s == button_seat)
            .unwrap_or(0)
    } else if let Some(bb) = bb_seat {
        ring.iter()
            .position(|&s| s == bb)
            .map(|p| (p + 1) % n)
            .unwrap_or(0)
    } else {
        ring.iter()
            .position(|&s| s == button_seat)
            .map(|p| (p + 3) % n)
            .unwrap_or(0)
    };

    let pf_order: Vec<u8> = (0..n).map(|k| ring[(start_pos + k) % n]).collect();
    let order_pos = |sno: u8| pf_order.iter().position(|&x| x == sno).unwrap_or(n);

    // Find insertion window in `events`: after last preflop post, before first non-preflop / uncalled / collect
    let first_pf_decision_idx = events
        .iter()
        .position(|e| e.street == Street::Preflop && e.action.is_decision());
    let after_posts_idx = events
        .iter()
        .rposition(|e| e.street == Street::Preflop && e.action.is_post())
        .map(|i| i + 1)
        .unwrap_or(0);
    let pf_end_idx = events
        .iter()
        .position(|e| {
            e.street != Street::Preflop
                || matches!(
                    e.action,
                    ActionKind::UncalledReturn | ActionKind::Collect | ActionKind::Show | ActionKind::Muck
                )
        })
        .unwrap_or(events.len());

    let mut new_events: Vec<RawEvent> = Vec::with_capacity(events.len() + omitted.len());
    let mut cursor_ord = 0usize; // next position in `pf_order` whose omitted fold hasn't been emitted yet

    let split_idx = first_pf_decision_idx.unwrap_or(after_posts_idx).min(pf_end_idx);
    new_events.extend_from_slice(&events[..split_idx]);

    for ev in &events[split_idx..pf_end_idx] {
        if ev.street == Street::Preflop && ev.action.is_decision() {
            let actor_ord = order_pos(ev.actor_seat);
            // Emit any omitted passive players strictly before this actor in clockwise order
            while cursor_ord < actor_ord && cursor_ord < n {
                let sno = pf_order[cursor_ord];
                if omitted.remove(&sno) {
                    new_events.push(RawEvent {
                        actor_seat: sno,
                        street: Street::Preflop,
                        action: ActionKind::Fold,
                        amount: 0,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: true,
                    });
                }
                cursor_ord += 1;
            }
            if actor_ord >= cursor_ord && actor_ord < n {
                cursor_ord = actor_ord + 1;
            }
        }
        new_events.push(ev.clone());
    }

    // Emit any remaining omitted passive players at the end of preflop in clockwise order
    while cursor_ord < n {
        let sno = pf_order[cursor_ord];
        if omitted.remove(&sno) {
            new_events.push(RawEvent {
                actor_seat: sno,
                street: Street::Preflop,
                action: ActionKind::Fold,
                amount: 0,
                is_raise_to: false,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 0,
                synthesized: true,
            });
        }
        cursor_ord += 1;
    }

    new_events.extend_from_slice(&events[pf_end_idx..]);
    *events = new_events;
}

/// Repair KingsHands/mined WPN sentinel stacks (`$-1.99`) or 1-cent clipped mined stacks
/// (`$0.49` posting `$0.50`, `$37.49` raising to `$37.50`) so `canonicalize_and_verify` does not clamp real bets.
fn repair_wpn_mined_stacks(
    seats: &mut [RawSeat],
    events: &[RawEvent],
    bb_units: Units,
    max_board_len: u8,
) {
    let n = seats.len();
    let mut seat_to_idx = [0xFFu8; 32];
    for (i, s) in seats.iter().enumerate() {
        if (s.seat_no as usize) < seat_to_idx.len() {
            seat_to_idx[s.seat_no as usize] = i as u8;
        }
    }

    let mut needed: Vec<Units> = vec![0; n];
    let mut peak_committed: Vec<Units> = vec![0; n];
    let mut allin_committed: Vec<Option<Units>> = vec![None; n];
    let mut street_bet: Vec<Units> = vec![0; n];
    let mut folded: Vec<bool> = vec![false; n];
    let mut st_decisions = [0u32; 4];
    let mut cur_street = Street::Preflop;

    for ev in events {
        if ev.street.is_betting_street() && ev.street != cur_street {
            cur_street = ev.street;
            street_bet.fill(0);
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
        if ev.action.is_decision() && (ev.street as usize) < 4 {
            st_decisions[ev.street as usize] += 1;
        }
        match ev.action {
            ActionKind::Fold => {
                folded[idx] = true;
            }
            ActionKind::PostAnte | ActionKind::PostDead => {
                needed[idx] += ev.amount.max(0);
                peak_committed[idx] = peak_committed[idx].max(needed[idx]);
            }
            ActionKind::PostSb | ActionKind::PostBb | ActionKind::PostStraddle => {
                needed[idx] += ev.amount.max(0);
                street_bet[idx] += ev.amount.max(0);
                peak_committed[idx] = peak_committed[idx].max(needed[idx]);
            }
            ActionKind::Call | ActionKind::Bet => {
                needed[idx] += ev.amount.max(0);
                street_bet[idx] += ev.amount.max(0);
                peak_committed[idx] = peak_committed[idx].max(needed[idx]);
            }
            ActionKind::Raise | ActionKind::AllIn => {
                let add = if ev.is_raise_to {
                    (ev.amount - street_bet[idx]).max(0)
                } else {
                    ev.amount.max(0)
                };
                needed[idx] += add;
                street_bet[idx] += add;
                peak_committed[idx] = peak_committed[idx].max(needed[idx]);
            }
            ActionKind::UncalledReturn => {
                let ret = ev.amount.max(0);
                needed[idx] = (needed[idx] - ret).max(0);
            }
            _ => {}
        }
        if ev.is_allin_marked && peak_committed[idx] > 0 {
            allin_committed[idx] = Some(peak_committed[idx]);
        }
    }

    let max_dealt_st: usize = if max_board_len >= 5 {
        3
    } else if max_board_len >= 4 {
        2
    } else if max_board_len >= 3 {
        1
    } else {
        0
    };
    let has_silent_postflop =
        max_dealt_st >= 1 && (1..=max_dealt_st).any(|s| st_decisions[s] == 0);
    let was_negative: Vec<bool> = seats.iter().map(|s| s.starting_stack < 0).collect();

    for i in 0..n {
        if was_negative[i] {
            // Mined negative sentinel (`$-1.99`) -> set to clean 100bb or needed stack
            seats[i].starting_stack = default_sentinel_stack(bb_units, peak_committed[i]);
        } else if peak_committed[i] > seats[i].starting_stack {
            // Mined stack slightly below actual bets placed (e.g. `$0.49` posting `$0.50`)
            seats[i].starting_stack = peak_committed[i];
        } else if let Some(ai_total) = allin_committed[i] {
            // HisHands WPN datamining writes an exact 100bb placeholder (`$400.00` at NL400) for newly
            // observed seats whose actual stack was not captured; an explicit `and is all-in` proves
            // their exact real starting stack was `ai_total`.
            if bb_units > 0
                && bb_units.checked_mul(100).is_some_and(|x| seats[i].starting_stack == x)
                && ai_total < seats[i].starting_stack
            {
                seats[i].starting_stack = ai_total;
            }
        }
    }

    // In KingsHands unknown-stack mined hands (`$-1.99`), an unacted postflop street means
    // the shorter active contender(s) committed their entire real stack (all-in without tag).
    // Always sort and clamp by `peak_committed` (never post-uncalled `needed`), so the covering
    // player with an uncalled bet is never clipped below the bet they actually put into the pot.
    if has_silent_postflop && was_negative.iter().any(|&v| v) {
        let mut active_neg: Vec<usize> = (0..n)
            .filter(|&i| was_negative[i] && !folded[i] && peak_committed[i] > 0)
            .collect();
        if active_neg.len() >= 2 {
            active_neg.sort_by_key(|&i| peak_committed[i]);
            for &i in &active_neg[..active_neg.len() - 1] {
                seats[i].starting_stack = peak_committed[i];
            }
        } else if active_neg.len() == 1 {
            let neg_i = active_neg[0];
            let has_other_live = (0..n)
                .any(|j| j != neg_i && !folded[j] && seats[j].starting_stack > peak_committed[j]);
            if has_other_live {
                seats[neg_i].starting_stack = peak_committed[neg_i];
            }
        }
    }
}

fn extract_wpn_pot_line_rake(line: &str) -> Units {
    for part in line.split('|') {
        let p = part.trim();
        if let Some(rest) = p.strip_prefix("Rake ") {
            if let Some(tok) = rest.split_whitespace().next() {
                if let Some(u) = parse_units(tok) {
                    return u.max(0);
                }
            }
        }
    }
    0
}

/// Detect whether WPN reported `collected`/`won` GROSS (including rake) or NET (after rake),
/// prefer exact showdown per-pot rake sum over corrupted side-pot Summary rake when it closes balance,
/// and deduct `total_fees` proportionally whenever WPN reported GROSS.
fn reconcile_wpn_gross_collects(
    seats: &[RawSeat],
    events: &mut [RawEvent],
    rake_units: &mut Units,
    last_pot_state_rake: Units,
    jackpot_units: Units,
    bb_units: Units,
    is_tournament: bool,
) -> bool {
    let n = seats.len();
    let mut seat_to_idx = [0xFFu8; 32];
    for (i, s) in seats.iter().enumerate() {
        if (s.seat_no as usize) < seat_to_idx.len() {
            seat_to_idx[s.seat_no as usize] = i as u8;
        }
    }

    let mut stacks: Vec<Units> = seats.iter().map(|s| s.starting_stack.max(0)).collect();
    let mut street_bet: Vec<Units> = vec![0; n];
    let mut cur_street = Street::Preflop;
    let mut total_put: Units = 0;
    let mut total_ret: Units = 0;
    let mut collects: Vec<(usize, Units)> = Vec::new();
    let mut has_uncalled = false;

    for (ev_i, ev) in events.iter().enumerate() {
        if ev.street.is_betting_street() && ev.street != cur_street {
            cur_street = ev.street;
            street_bet.fill(0);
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
                total_put += add;
            }
            ActionKind::PostSb | ActionKind::PostBb | ActionKind::PostStraddle | ActionKind::PostAutoAllin => {
                let add = ev.amount.max(0).min(stacks[idx]);
                stacks[idx] -= add;
                street_bet[idx] += add;
                total_put += add;
            }
            ActionKind::Call | ActionKind::Bet => {
                let add = ev.amount.max(0).min(stacks[idx]);
                stacks[idx] -= add;
                street_bet[idx] += add;
                total_put += add;
            }
            ActionKind::Raise | ActionKind::AllIn => {
                let desired = if ev.is_raise_to {
                    (ev.amount - street_bet[idx]).max(0)
                } else {
                    ev.amount.max(0)
                };
                let add = desired.min(stacks[idx]);
                stacks[idx] -= add;
                street_bet[idx] += add;
                total_put += add;
            }
            ActionKind::UncalledReturn => {
                has_uncalled = true;
                let ret = ev.amount.max(0);
                stacks[idx] += ret;
                total_ret += ret;
            }
            ActionKind::Collect | ActionKind::CashOut => {
                collects.push((ev_i, ev.amount.max(0)));
            }
            _ => {}
        }
    }

    let sum_col: Units = collects.iter().map(|(_, a)| *a).sum();
    let gross_pot = total_put - total_ret;
    let tol = 100.max(bb_units / 100);

    // If showdown `Main pot | Rake + Side pot | Rake` closes the exact chip balance while
    // Summary's `Rake` does not (known KingsHands/WPN side-pot summary bug), adopt the exact pot-line rake!
    // Also recover total cash rake when Summary only printed the river side-pot rake (smaller than
    // the earlier street's `Main pot | Rake`, e.g. $0.20 vs $2.91 on a $3.00-capped NL100 pot).
    if last_pot_state_rake > 0 && last_pot_state_rake != *rake_units {
        let imb_summary = (gross_pot - sum_col - *rake_units - jackpot_units).abs();
        let imb_potline = (gross_pot - sum_col - last_pot_state_rake - jackpot_units).abs();
        if imb_potline <= tol && imb_potline < imb_summary {
            *rake_units = last_pot_state_rake;
        } else if !is_tournament
            && sum_col > 0
            && last_pot_state_rake > *rake_units
            && gross_pot > sum_col.saturating_add(jackpot_units)
        {
            let implied_rake = gross_pot - sum_col.saturating_add(jackpot_units);
            if implied_rake >= last_pot_state_rake
                && (implied_rake as i128) * 10 <= gross_pot as i128
            {
                *rake_units = implied_rake;
            }
        }
    }

    let total_fees = (*rake_units).saturating_add(jackpot_units);
    if total_fees <= 0 {
        return !has_uncalled && gross_pot - sum_col > tol;
    }

    let net_pot = gross_pot - total_fees;

    // If sum_col is strictly closer to gross_pot than net_pot (and matches gross_pot within tol),
    // WPN reported payouts GROSS of rake — deduct total_fees proportionally!
    let diff_gross = (sum_col - gross_pot).abs();
    let diff_net = (sum_col - net_pot).abs();
    if diff_gross <= tol && diff_gross < diff_net {
        let excess = (sum_col - net_pot).max(0);
        deduct_proportionally(&mut collects, excess);
        for (ev_i, new_amt) in &collects {
            events[*ev_i].amount = *new_amt;
        }
    }

    let net_collected: Units = collects.iter().map(|(_, amount)| *amount).sum();
    !has_uncalled && gross_pot - net_collected - total_fees > tol
}
