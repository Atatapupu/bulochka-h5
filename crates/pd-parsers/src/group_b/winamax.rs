use crate::group_a::ps_common::{
    classify_collect_pot_bucket, parse_collect_board_idx,
    parse_required_collect_amount_and_validate_tail, strip_action_keyword_ws, StreetProgression,
};
use crate::group_b::common::{
    detect_currency, detect_game_type, extract_summary_won_amount, extract_table_name,
    match_player_prefix_if, parse_blinds_paren_with_slice, parse_button_seat,
    parse_cards_in_brackets, parse_level, parse_table_max, parse_timestamp_utc,
    slice_has_currency_marker, split_stack_bounty,
};
use crate::tournament_meta::{
    detect_tournament_format_canonical, parse_tournament_buyin_with_context, ParsedBuyin,
};
use crate::RoomParser;
use pd_model::{
    parse_units,
    pot_layers::{is_summary_monetary_line, parse_summary_pot_line_strict},
    ActionKind, BoardSet, Currency, GameFormat, HoleCards, QuarantineReason, RawEvent,
    RawParsedHand, RawSeat, Room, Street, Units,
};
use std::collections::HashMap;

/// Winamax parser supporting Cash, MTT, PKO (bounties in seat lines), Expresso, Go Fast.
///
/// Handles all Winamax quirks verified against real hand histories:
/// - Quoted & unquoted Tournament headers, CashGame headers, negative tournament levels (`level: -1`).
/// - `€` currency amounts and PKO bounties in seat lines (`(18350, 10€ bounty)` or `(18350, 18350 bounty)`).
/// - Actions without colon, `][` without space on Turn/River (`[3c As 4s][Jd]`).
/// - Missing `Uncalled bet`: computed from contributor difference and deducted from Winamax's
///   gross `collected` payout so chip balance = 0 and net matches to the cent.
/// - HU push over all-in written as raise (`winamax-raise-over-allin`): normalized cleanly to `Call`.
/// - Dead SB hands.
pub struct WinamaxParser;

impl RoomParser for WinamaxParser {
    fn room(&self) -> Room {
        Room::Winamax
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let first = match raw_hand
            .trim_start_matches('\u{feff}')
            .lines()
            .find(|l| !l.trim().is_empty())
        {
            Some(l) => l.trim(),
            None => return false,
        };
        first.starts_with("Winamax Poker")
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        let trimmed = raw_hand.trim_start_matches('\u{feff}');
        let lines: Vec<&str> = trimmed.lines().map(|l| l.trim_end_matches('\r')).collect();
        let header_idx = lines
            .iter()
            .position(|l| !l.trim().is_empty())
            .ok_or_else(|| QuarantineReason::ParseError("empty Winamax hand".into()))?;
        let header = lines[header_idx].trim();

        // Extract HandId: `#2199172320981942274-12-1641064861`
        let hand_id = extract_winamax_hand_id(header).ok_or_else(|| {
            QuarantineReason::ParseError(format!("missing Winamax HandId: {header}"))
        })?;

        // Blinds `(ante/sb/bb)` or `(sb/bb)`
        let (sb_units, bb_units, mut ante_units, blinds_slice) =
            parse_blinds_paren_with_slice(header).ok_or(QuarantineReason::InvalidBigBlind)?;

        let header_lo = header.to_ascii_lowercase();
        let blinds_have_currency = slice_has_currency_marker(blinds_slice);
        let has_explicit_tour = header_lo.contains("tournament")
            || header_lo.contains("expresso")
            || header_lo.contains("sit&go")
            || header_lo.contains("sit & go")
            || header_lo.contains("buyin:")
            || header_lo.contains("level:");
        let is_fast_fold_mode = header_lo.contains("go fast")
            || header_lo.contains("gofast")
            || header_lo.contains("hold-up")
            || header_lo.contains("holdup")
            || (header_lo.contains("escape") && (!has_explicit_tour || blinds_have_currency));
        let mut is_tournament = has_explicit_tour && !blinds_have_currency && !is_fast_fold_mode;

        let has_ko_word = header_lo
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| matches!(w, "ko" | "pko"));
        let mut format = if is_fast_fold_mode {
            GameFormat::SnapZoom
        } else if !is_tournament {
            GameFormat::Cash
        } else if header_lo.contains("expresso") {
            GameFormat::BlastSpin
        } else if header_lo.contains("sit&go") || header_lo.contains("sit & go") {
            GameFormat::Sng
        } else if header_lo.contains("mystery") {
            GameFormat::MysteryBounty
        } else if has_ko_word
            || header_lo.contains("bounty")
            || header_lo.contains("knockout")
            || header_lo.contains("knock-out")
            || header_lo.contains("kill the")
            || header_lo.contains("space ko")
        {
            GameFormat::Pko
        } else {
            GameFormat::Mtt
        };

        let game_type = detect_game_type(header);

        // Level (may be negative, e.g. `level: -1`!)
        let tournament_level = if let Some(lpos) = header_lo.find("level:") {
            let after = header[lpos + 6..].trim_start();
            let tok = after.split_whitespace().next().unwrap_or("");
            parse_level(tok)
        } else {
            0
        };

        let pb = if let Some(bpos) = header_lo.find("buyin:") {
            let after = &header[bpos + 6..];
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
        let (buyin_cents, bounty_pool_cents) = (pb.buyin_cents, pb.bounty_pool_cents);
        let buyin_currency = pb.currency;
        let buyin_known = pb.known;

        let timestamp_utc = parse_timestamp_utc(header);

        // Table line: `Table: 'AFTER WORK(512034707)#0001' 6-max (real money) Seat #5 is the button`
        let mut table_name = String::new();
        let mut table_max: u8 = 0;
        let mut button_seat: u8 = 0;
        let mut seats: Vec<RawSeat> = Vec::new();
        let mut seat_map: HashMap<String, usize> = HashMap::new();
        let mut names_desc: Vec<(String, u8)> = Vec::new();
        let mut has_bounty_in_seats = false;
        let mut has_currency_in_seat_stacks = false;
        let mut body_start = header_idx + 1;
        let mut saw_table = false;

        for (idx, &raw_line) in lines.iter().enumerate().skip(header_idx + 1) {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if !saw_table && (line.starts_with("Table:") || line.starts_with("Table ")) {
                saw_table = true;
                if let Some(tn) = extract_table_name(line) {
                    table_name = tn.to_string();
                }
                table_max = parse_table_max(line).unwrap_or(0);
                button_seat = parse_button_seat(line).unwrap_or(0);
                body_start = idx + 1;
                continue;
            }
            if line.starts_with("Seat ") {
                if let Some((seat, saw_bounty, stack_has_currency)) = parse_winamax_seat_line(line) {
                    if seat.seat_no == 0 || (seat.seat_no as usize) >= 32 {
                        continue;
                    }
                    if seats.len() >= 32 {
                        return Err(QuarantineReason::ParseError(
                            "winamax: too many seats".into(),
                        ));
                    }
                    let sno = seat.seat_no;
                    if seats.iter().any(|s| s.seat_no == sno) {
                        continue;
                    }
                    if saw_bounty {
                        has_bounty_in_seats = true;
                    }
                    if stack_has_currency {
                        has_currency_in_seat_stacks = true;
                    }
                    let sidx = seats.len();
                    let sname = seat.player_name.clone();
                    seat_map.insert(sname.clone(), sidx);
                    names_desc.push((sname, sno));
                    seats.push(seat);
                }
                body_start = idx + 1;
                continue;
            }
            body_start = idx;
            break;
        }

        if seats.len() < 2 {
            return Err(QuarantineReason::TooFewSeats);
        }
        if table_max == 0 {
            table_max = seats.len() as u8;
        }

        // Tournament ID from `(512034707)#0001` in table name, fallback to first segment of HandId
        let mut tournament_id = if is_tournament {
            extract_winamax_tour_id(&table_name)
                .or_else(|| hand_id.split('-').next().map(|s| s.to_string()))
        } else {
            None
        };

        names_desc.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

        let n = seats.len();
        let mut seat_to_idx = [0xFFu8; 32];
        for (i, s) in seats.iter().enumerate() {
            if (s.seat_no as usize) < seat_to_idx.len() {
                seat_to_idx[s.seat_no as usize] = i as u8;
            }
        }

        let mut events: Vec<RawEvent> = Vec::new();
        let mut boards = BoardSet::EMPTY;
        let mut street_prog = StreetProgression::default();
        let mut current_street = Street::Preflop;
        let mut in_summary = false;
        let mut rake_units: Units = 0;
        let mut splash_dropped_units: Units = 0;
        let mut total_pot_reported: Option<Units> = None;
        let mut summary_monetary_buf = String::new();

        // Live tracking to compute per-street Uncalled bet (excluding PostDead & PostAnte)
        // AND normalize HU raise-over-allin
        let mut stacks: Vec<Units> = seats.iter().map(|s| s.starting_stack.max(0)).collect();
        let mut put: Vec<Units> = vec![0; n];
        let mut street_put: Vec<Units> = vec![0; n];
        let mut folded: Vec<bool> = vec![false; n];
        let mut allin: Vec<bool> = vec![false; n];
        let mut normalized_excess: Vec<Units> = vec![0; n];
        let mut uncalled_by_seat: Vec<Units> = vec![0; n];
        let mut total_returned: Units = 0;
        let mut max_bet: Units = 0;

        let flush_uncalled = |street: Street,
                              seats: &[RawSeat],
                              folded: &[bool],
                              street_put: &mut [Units],
                              stacks: &mut [Units],
                              allin: &mut [bool],
                              uncalled_by_seat: &mut [Units],
                              total_returned: &mut Units,
                              events: &mut Vec<RawEvent>| {
            if !street.is_betting_street() || street_put.is_empty() {
                return;
            }
            let mut max1: Units = 0;
            let mut max2: Units = 0;
            let mut leader: Option<usize> = None;
            for (i, &b) in street_put.iter().enumerate() {
                if b > max1 {
                    max2 = max1;
                    max1 = b;
                    leader = Some(i);
                } else if b > max2 {
                    max2 = b;
                }
            }
            let excess = max1 - max2;
            if excess > 0 {
                if let Some(i) = leader {
                    if !folded[i] {
                        stacks[i] += excess;
                        if stacks[i] > 0 {
                            allin[i] = false;
                        }
                        street_put[i] -= excess;
                        uncalled_by_seat[i] += excess;
                        *total_returned += excess;
                        events.push(RawEvent::simple(
                            seats[i].seat_no,
                            street,
                            ActionKind::UncalledReturn,
                            excess,
                        ));
                    }
                }
            }
        };

        let mut collected_list: Vec<(usize, u8, Units)> = Vec::new(); // (seat_idx, board_idx, amt)
        let mut summary_collects: Vec<(usize, Units)> = Vec::new();
        let mut seat_had_activity = vec![false; n];

        for &raw_line in &lines[body_start..] {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(after_esc) = line
                .strip_prefix("Escape to Pot:")
                .or_else(|| line.strip_prefix("Escape to pot:"))
            {
                let rem = after_esc.trim();
                let rem = rem.strip_prefix("total").unwrap_or(rem).trim();
                if let Some(u) = parse_units(rem.split_whitespace().next().unwrap_or("")) {
                    if u > 0 {
                        splash_dropped_units += u;
                    }
                }
                continue;
            }
            if line.starts_with("*** ") {
                if line.starts_with("*** ANTE/BLINDS ***") {
                    if current_street != Street::Preflop {
                        return Err(QuarantineReason::InvalidAction(
                            "out-of-order ANTE/BLINDS header".into(),
                        ));
                    }
                    current_street = Street::Preflop;
                } else if line.starts_with("*** PRE-FLOP ***") {
                    street_prog.on_hole_cards()?;
                    current_street = Street::Preflop;
                } else if line.starts_with("*** SUMMARY ***") {
                    flush_uncalled(
                        current_street,
                        &seats,
                        &folded,
                        &mut street_put,
                        &mut stacks,
                        &mut allin,
                        &mut uncalled_by_seat,
                        &mut total_returned,
                        &mut events,
                    );
                    in_summary = true;
                } else if line.starts_with("*** SHOW DOWN ***") || line.starts_with("*** SHOWDOWN ***") {
                    flush_uncalled(
                        current_street,
                        &seats,
                        &folded,
                        &mut street_put,
                        &mut stacks,
                        &mut allin,
                        &mut uncalled_by_seat,
                        &mut total_returned,
                        &mut events,
                    );
                    street_prog.on_showdown(0)?;
                    current_street = Street::Showdown;
                } else if line.starts_with("*** FLOP ***") {
                    let cards = parse_cards_in_brackets(line);
                    street_prog.apply_street_board(0, Street::Flop, &cards, &mut boards)?;
                    flush_uncalled(
                        current_street,
                        &seats,
                        &folded,
                        &mut street_put,
                        &mut stacks,
                        &mut allin,
                        &mut uncalled_by_seat,
                        &mut total_returned,
                        &mut events,
                    );
                    current_street = Street::Flop;
                    street_put.fill(0);
                    max_bet = 0;
                } else if line.starts_with("*** TURN ***") {
                    let cards = parse_cards_in_brackets(line);
                    street_prog.apply_street_board(0, Street::Turn, &cards, &mut boards)?;
                    flush_uncalled(
                        current_street,
                        &seats,
                        &folded,
                        &mut street_put,
                        &mut stacks,
                        &mut allin,
                        &mut uncalled_by_seat,
                        &mut total_returned,
                        &mut events,
                    );
                    current_street = Street::Turn;
                    street_put.fill(0);
                    max_bet = 0;
                } else if line.starts_with("*** RIVER ***") {
                    let cards = parse_cards_in_brackets(line);
                    street_prog.apply_street_board(0, Street::River, &cards, &mut boards)?;
                    flush_uncalled(
                        current_street,
                        &seats,
                        &folded,
                        &mut street_put,
                        &mut stacks,
                        &mut allin,
                        &mut uncalled_by_seat,
                        &mut total_returned,
                        &mut events,
                    );
                    current_street = Street::River;
                    street_put.fill(0);
                    max_bet = 0;
                }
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
                } else if let Some((sno, tail)) =
                    crate::group_b::common::parse_summary_seat_header(line)?
                {
                    if (sno as usize) < seat_to_idx.len() && seat_to_idx[sno as usize] != 0xFF {
                        let idx = seat_to_idx[sno as usize] as usize;
                        let after_name = if seats[idx].player_name.is_empty() {
                            Some(tail)
                        } else {
                            crate::group_b::common::strip_summary_seat_player_name(
                                tail,
                                sno,
                                &seats,
                            )
                        };
                        let Some(valid_tail) = after_name else {
                            if extract_summary_won_amount(tail)?.is_some()
                                || tail.contains(" showed [")
                                || tail.contains(" mucked [")
                            {
                                return Err(QuarantineReason::ParseError(format!(
                                    "Winamax summary player name mismatch on Seat {sno}"
                                )));
                            }
                            continue;
                        };
                        if valid_tail.contains("showed [") {
                            let cards = parse_cards_in_brackets(valid_tail);
                            if !cards.is_empty() && seats[idx].hole_cards.is_empty() {
                                seats[idx].hole_cards = HoleCards::from_slice(&cards);
                            }
                            seats[idx].showed_hand = true;
                        }
                        if let Some(amt) = extract_summary_won_amount(valid_tail)? {
                            if amt < 0 {
                                return Err(QuarantineReason::ParseError(format!(
                                    "Winamax negative summary won amount on Seat {sno}"
                                )));
                            }
                            if amt > 0 {
                                seat_had_activity[idx] = true;
                            }
                            summary_collects.push((idx, amt));
                        }
                    } else if extract_summary_won_amount(tail)?.is_some()
                        || tail.contains(" showed [")
                        || tail.contains(" mucked [")
                    {
                        return Err(QuarantineReason::ParseError(format!(
                            "Winamax summary references unknown Seat {sno}"
                        )));
                    }
                } else if is_summary_monetary_line(line) {
                    if !summary_monetary_buf.is_empty() {
                        summary_monetary_buf.push('\n');
                    }
                    summary_monetary_buf.push_str(line);
                }
                continue;
            }

            // `Dealt to <nick> [cards]`
            if let Some(rest) = line.strip_prefix("Dealt to ") {
                if let Some(open) = rest.rfind('[') {
                    let nick = rest[..open].trim();
                    let cards = parse_cards_in_brackets(&rest[open..]);
                    if !cards.is_empty() {
                        if let Some(&idx) = seat_map.get(nick) {
                            seats[idx].hole_cards = HoleCards::from_slice(&cards);
                            seats[idx].is_hero = true;
                            seat_had_activity[idx] = true;
                        }
                    }
                } else if is_summary_monetary_line(line) {
                    if !summary_monetary_buf.is_empty() {
                        summary_monetary_buf.push('\n');
                    }
                    summary_monetary_buf.push_str(line);
                }
                continue;
            }

            // Match player prefix (longest name with a valid Winamax verb suffix first)
            let Some((sno, rest_after)) =
                match_player_prefix_if(line, &names_desc, looks_like_winamax_player_action)
            else {
                continue;
            };
            let Some(idx) = seat_to_idx
                .get(sno as usize)
                .copied()
                .map(usize::from)
                .filter(|&i| i < stacks.len())
            else {
                continue;
            };
            let rest_norm = pd_model::pot_layers::normalize_summary_ws(rest_after);
            let rest = rest_norm.trim_start().trim_start_matches(':').trim();
            let is_allin = rest.contains("and is all-in");
            let clean = rest.trim_end_matches("and is all-in").trim();

            if let Some(after) = clean.strip_prefix("posts ante ") {
                if let Some(amt) = parse_units(after.split_whitespace().next().unwrap_or("")) {
                    if amt > 0 && ante_units == 0 {
                        ante_units = amt;
                    }
                    let add = amt.max(0).min(stacks[idx]);
                    stacks[idx] -= add;
                    put[idx] += add;
                    if stacks[idx] == 0 && add > 0 {
                        allin[idx] = true;
                    }
                    seat_had_activity[idx] = true;
                    let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostAnte, amt);
                    ev.is_allin_marked = is_allin;
                    events.push(ev);
                }
            } else if let Some(after) = clean.strip_prefix("posts small blind ") {
                if let Some(amt) = parse_units(after.split_whitespace().next().unwrap_or("")) {
                    let add = amt.max(0).min(stacks[idx]);
                    stacks[idx] -= add;
                    put[idx] += add;
                    street_put[idx] += add;
                    if street_put[idx] > max_bet {
                        max_bet = street_put[idx];
                    }
                    if stacks[idx] == 0 && add > 0 {
                        allin[idx] = true;
                    }
                    seat_had_activity[idx] = true;
                    let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostSb, amt);
                    ev.is_allin_marked = is_allin;
                    events.push(ev);
                }
            } else if let Some(after) = clean.strip_prefix("posts big blind ") {
                if let Some(amt) = parse_units(after.split_whitespace().next().unwrap_or("")) {
                    let add = amt.max(0).min(stacks[idx]);
                    stacks[idx] -= add;
                    put[idx] += add;
                    street_put[idx] += add;
                    if street_put[idx] > max_bet {
                        max_bet = street_put[idx];
                    }
                    if stacks[idx] == 0 && add > 0 {
                        allin[idx] = true;
                    }
                    seat_had_activity[idx] = true;
                    let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostBb, amt);
                    ev.is_allin_marked = is_allin;
                    events.push(ev);
                }
            } else if let Some(after) = clean
                .strip_prefix("posts dead blind ")
                .or_else(|| clean.strip_prefix("posts dead "))
            {
                if let Some(amt) = parse_units(after.split_whitespace().next().unwrap_or("")) {
                    let add = amt.max(0).min(stacks[idx]);
                    stacks[idx] -= add;
                    put[idx] += add;
                    if stacks[idx] == 0 && add > 0 {
                        allin[idx] = true;
                    }
                    seat_had_activity[idx] = true;
                    events.push(RawEvent::simple(sno, Street::Preflop, ActionKind::PostDead, amt));
                }
            } else if clean == "folds" || clean.starts_with("folds ") {
                folded[idx] = true;
                seat_had_activity[idx] = true;
                events.push(RawEvent::simple(sno, current_street, ActionKind::Fold, 0));
            } else if clean == "checks" || clean.starts_with("checks ") {
                seat_had_activity[idx] = true;
                events.push(RawEvent::simple(sno, current_street, ActionKind::Check, 0));
            } else if let Some(after) = clean.strip_prefix("calls ") {
                if let Some(amt) = parse_units(after.split_whitespace().next().unwrap_or("")) {
                    let add = amt.max(0).min(stacks[idx]);
                    stacks[idx] -= add;
                    put[idx] += add;
                    street_put[idx] += add;
                    if stacks[idx] == 0 || is_allin {
                        allin[idx] = true;
                    }
                    seat_had_activity[idx] = true;
                    let mut ev = RawEvent::simple(sno, current_street, ActionKind::Call, amt);
                    ev.is_allin_marked = is_allin;
                    events.push(ev);
                }
            } else if let Some(after) = clean.strip_prefix("bets ") {
                if let Some(amt) = parse_units(after.split_whitespace().next().unwrap_or("")) {
                    let add = amt.max(0).min(stacks[idx]);
                    stacks[idx] -= add;
                    put[idx] += add;
                    street_put[idx] += add;
                    if street_put[idx] > max_bet {
                        max_bet = street_put[idx];
                    }
                    if stacks[idx] == 0 || is_allin {
                        allin[idx] = true;
                    }
                    seat_had_activity[idx] = true;
                    let mut ev = RawEvent::simple(sno, current_street, ActionKind::Bet, amt);
                    ev.is_allin_marked = is_allin;
                    events.push(ev);
                }
            } else if let Some(after) = clean.strip_prefix("raises ") {
                if let Some(to_pos) = after.find(" to ") {
                    if let Some(to_amt) = parse_units(after[to_pos + 4..].split_whitespace().next().unwrap_or("")) {
                        let desired_add = (to_amt - street_put[idx]).max(0).min(stacks[idx]);
                        let new_bet = street_put[idx] + desired_add;

                        // Normalize Winamax HU push over all-in written as raise:
                        // If every other non-folded seat is ALREADY all-in (zero other live players with chips),
                        // convert this raise into a Call for the exact amount needed to match `max_bet`!
                        let other_live_with_chips = (0..n)
                            .any(|j| j != idx && !folded[j] && !allin[j] && stacks[j] > 0);
                        let any_other_allin = (0..n).any(|j| j != idx && !folded[j] && allin[j]);
                        if !other_live_with_chips && any_other_allin && max_bet > 0 && new_bet > max_bet {
                            let call_amt = (max_bet - street_put[idx]).max(0).min(stacks[idx]);
                            let fake_excess = (desired_add - call_amt).max(0);
                            normalized_excess[idx] += fake_excess;
                            stacks[idx] -= call_amt;
                            put[idx] += call_amt;
                            street_put[idx] += call_amt;
                            if stacks[idx] == 0 {
                                allin[idx] = true;
                            }
                            seat_had_activity[idx] = true;
                            events.push(RawEvent {
                                actor_seat: sno,
                                street: current_street,
                                action: ActionKind::Call,
                                amount: call_amt,
                                is_raise_to: false,
                                is_allin_marked: stacks[idx] == 0,
                                board_idx: 0,
                                time_ms: 0,
                                synthesized: false,
                            });
                        } else {
                            stacks[idx] -= desired_add;
                            put[idx] += desired_add;
                            street_put[idx] = new_bet;
                            if new_bet > max_bet {
                                max_bet = new_bet;
                            }
                            if stacks[idx] == 0 || is_allin {
                                allin[idx] = true;
                            }
                            seat_had_activity[idx] = true;
                            events.push(RawEvent {
                                actor_seat: sno,
                                street: current_street,
                                action: ActionKind::Raise,
                                amount: to_amt,
                                is_raise_to: true,
                                is_allin_marked: is_allin,
                                board_idx: 0,
                                time_ms: 0,
                                synthesized: false,
                            });
                        }
                    }
                }
            } else if clean.starts_with("shows [") {
                flush_uncalled(
                    current_street,
                    &seats,
                    &folded,
                    &mut street_put,
                    &mut stacks,
                    &mut allin,
                    &mut uncalled_by_seat,
                    &mut total_returned,
                    &mut events,
                );
                let cards = parse_cards_in_brackets(clean);
                if !cards.is_empty() && seats[idx].hole_cards.is_empty() {
                    seats[idx].hole_cards = HoleCards::from_slice(&cards);
                }
                seats[idx].showed_hand = true;
                seat_had_activity[idx] = true;
                let show_street = if !collected_list.is_empty() {
                    Street::Showdown
                } else {
                    current_street
                };
                events.push(RawEvent::simple(sno, show_street, ActionKind::Show, 0));
            } else if clean.starts_with("mucks") {
                flush_uncalled(
                    current_street,
                    &seats,
                    &folded,
                    &mut street_put,
                    &mut stacks,
                    &mut allin,
                    &mut uncalled_by_seat,
                    &mut total_returned,
                    &mut events,
                );
                seats[idx].mucked_hand = true;
                seat_had_activity[idx] = true;
                let show_street = if !collected_list.is_empty() {
                    Street::Showdown
                } else {
                    current_street
                };
                events.push(RawEvent::simple(sno, show_street, ActionKind::Muck, 0));
            } else if let Some(after) = strip_action_keyword_ws(clean, "collected") {
                let (amt, _) =
                    parse_required_collect_amount_and_validate_tail(after, "winamax collected")?;
                let is_side_pot = pd_model::pot_layers::contains_side_pot_kw(after);
                let bidx = parse_collect_board_idx(after, 0, false, is_side_pot, true)?;
                let _ = classify_collect_pot_bucket(after)?;
                if bidx > 0
                    && boards.lens.get(bidx as usize).copied().unwrap_or(0) == 0
                {
                    return Err(QuarantineReason::ParseError(format!(
                        "winamax collected references nonexistent board {}",
                        bidx + 1
                    )));
                }
                seat_had_activity[idx] = true;
                collected_list.push((idx, bidx, amt));
            }
        }

        if !summary_monetary_buf.is_empty() {
            let strict = parse_summary_pot_line_strict(&summary_monetary_buf);
            if let Some(err_msg) = strict.first_error() {
                return Err(QuarantineReason::ParseError(err_msg));
            }
            rake_units = strict
                .rake
                .checked_add(strict.jackpot)
                .and_then(|v| v.checked_add(strict.splash_fee))
                .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
            if let Some(tp) = strict.total_pot.as_ref().and_then(|r| r.as_ref().ok().copied()) {
                total_pot_reported = Some(tp);
            }
        }

        // Flush any remaining uncalled live bet on the final betting street (when hand had no Summary/Showdown line)
        flush_uncalled(
            current_street,
            &seats,
            &folded,
            &mut street_put,
            &mut stacks,
            &mut allin,
            &mut uncalled_by_seat,
            &mut total_returned,
            &mut events,
        );

        // Track raw action collects per seat before uncalled deduction so we can reconcile
        // against summary winnings (`R14-P1-10`).
        let action_had_collect = !collected_list.is_empty();
        let mut raw_action_by_seat = vec![0i128; n];
        for &(sidx, _, amt) in &collected_list {
            if sidx < n && amt > 0 {
                raw_action_by_seat[sidx] += amt as i128;
            }
        }

        // Fallback to summary collects if action section had none
        if collected_list.is_empty() {
            for &(idx, amt) in &summary_collects {
                if amt > 0 {
                    collected_list.push((idx, 0, amt));
                }
            }
        }

        // 1) Deduct any fake HU raise-over-allin excess that Winamax included in collected
        let total_put: Units = put.iter().sum();
        let excess_sum_i: i128 = normalized_excess.iter().map(|&x| x as i128).sum();
        if excess_sum_i > 0 {
            if let Some(rep) = total_pot_reported {
                let rep_i = rep as i128;
                let raw_gross_i = (total_put as i128) + (splash_dropped_units as i128) + excess_sum_i;
                let tol_ex = if rake_units == 0 && splash_dropped_units == 0 {
                    0i128
                } else {
                    100.max(bb_units / 100) as i128
                };
                if (rep_i - raw_gross_i).abs() <= tol_ex
                    || (rep_i - (raw_gross_i - (rake_units as i128))).abs() <= tol_ex
                {
                    let adj = rep_i - excess_sum_i;
                    if adj >= 0 && adj <= i64::MAX as i128 {
                        total_pot_reported = Some(adj as Units);
                    }
                }
            }
        }
        let mut total_col: Units = collected_list.iter().map(|(_, _, a)| *a).sum();
        for idx in 0..n {
            if normalized_excess[idx] > 0 && total_col > total_put + splash_dropped_units - rake_units {
                let mut rest = normalized_excess[idx].min(total_col - (total_put + splash_dropped_units - rake_units));
                for c in collected_list.iter_mut().rev() {
                    if rest <= 0 {
                        break;
                    }
                    if c.0 == idx && c.2 > 0 {
                        let d = rest.min(c.2);
                        c.2 -= d;
                        total_col -= d;
                        rest -= d;
                    }
                }
            }
        }

        // 2) If Winamax included any per-street uncalled bet inside `collected`
        //    (total_col ≈ total_put - rake), subtract it from that seat's collected payout!
        if total_returned > 0 {
            let expected_net_col = total_put + splash_dropped_units - total_returned - rake_units;
            let mut over_col = total_col - expected_net_col;
            if over_col > 0 {
                for idx in 0..n {
                    if over_col <= 0 {
                        break;
                    }
                    let seat_unc = uncalled_by_seat[idx];
                    if seat_unc <= 0 {
                        continue;
                    }
                    let mut rest = over_col.min(seat_unc);
                    for c in collected_list.iter_mut().rev() {
                        if rest <= 0 {
                            break;
                        }
                        if c.0 == idx && c.2 > 0 {
                            let d = rest.min(c.2);
                            c.2 -= d;
                            over_col -= d;
                            rest -= d;
                        }
                    }
                }
            }
        }

        // Verify body vs summary agreement per seat when both exist (`R14-P1-10`, `R15-P1-10`)
        if action_had_collect && !summary_collects.is_empty() {
            let mut sum_by_seat = vec![0i128; n];
            let mut has_sum = vec![false; n];
            for &(sidx, amt) in &summary_collects {
                if sidx < n && amt >= 0 {
                    sum_by_seat[sidx] += amt as i128;
                    has_sum[sidx] = true;
                }
            }
            let mut net_action_by_seat = vec![0i128; n];
            for &(sidx, _, amt) in &collected_list {
                if sidx < n && amt > 0 {
                    net_action_by_seat[sidx] += amt as i128;
                }
            }
            let tol = 0i128;
            for sidx in 0..n {
                if !has_sum[sidx] {
                    continue;
                }
                let d_raw = (sum_by_seat[sidx] - raw_action_by_seat[sidx]).abs();
                let d_net = (sum_by_seat[sidx] - net_action_by_seat[sidx]).abs();
                if d_raw.min(d_net) > tol {
                    return Err(QuarantineReason::ChipImbalance {
                        imbalance_units: d_raw.min(d_net).clamp(1, i64::MAX as i128) as Units,
                        bb_units,
                    });
                }
            }
        }

        // Emit remaining net Collect events
        for (idx, bidx, amt) in collected_list {
            if amt > 0 {
                let mut ev = RawEvent::simple(
                    seats[idx].seat_no,
                    Street::Showdown,
                    ActionKind::Collect,
                    amt,
                );
                ev.board_idx = bidx;
                events.push(ev);
            }
        }

        // Drop inactive / sitting-out seats with zero activity in the hand
        let seats: Vec<RawSeat> = seats
            .into_iter()
            .enumerate()
            .filter(|(i, _)| seat_had_activity[*i])
            .map(|(_, mut s)| {
                s.is_sitting_out = false;
                s
            })
            .collect();
        if seats.len() < 2 {
            return Err(QuarantineReason::TooFewSeats);
        }

        // Enforce Cash classification if non-zero rake or currency seat stacks appear without tournament metadata
        if is_tournament
            && (rake_units > 0
                || (has_currency_in_seat_stacks && buyin_cents == 0 && tournament_level == 0))
        {
            is_tournament = false;
            tournament_id = None;
            format = if is_fast_fold_mode {
                GameFormat::SnapZoom
            } else {
                GameFormat::Cash
            };
        }
        let currency = if is_tournament {
            Currency::Chips
        } else {
            let c = detect_currency(blinds_slice, false);
            if c != Currency::Usd || blinds_slice.contains('$') {
                c
            } else {
                let hc = detect_currency(header, false);
                if hc == Currency::Usd && !header.contains('$') {
                    Currency::Eur
                } else {
                    hc
                }
            }
        };

        let final_format = if is_fast_fold_mode {
            GameFormat::SnapZoom
        } else if is_tournament {
            detect_tournament_format_canonical(
                Room::Winamax,
                header,
                "",
                has_bounty_in_seats,
                bounty_pool_cents,
            )
        } else {
            let _ = format;
            GameFormat::Cash
        };

        Ok(RawParsedHand {
            room: Room::Winamax,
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
            straddle_units: 0,
            buyin_cents,
            bounty_pool_cents,
            buyin_currency,
            buyin_known,
            tournament_level,
            rake_units,
            splash_fee_units: 0,
            splash_dropped_units,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats,
            events,
            boards,
            raw_text: raw_hand.to_string(),
        })
    }
}

fn looks_like_winamax_player_action(rest: &str) -> bool {
    let norm = pd_model::pot_layers::normalize_summary_ws(rest);
    let s = norm.trim_start().trim_start_matches(':').trim_start();
    s.starts_with("posts ante ")
        || s.starts_with("posts small blind ")
        || s.starts_with("posts big blind ")
        || s.starts_with("posts dead blind ")
        || s.starts_with("posts dead ")
        || s == "folds"
        || s.starts_with("folds ")
        || s == "checks"
        || s.starts_with("checks ")
        || s.starts_with("calls ")
        || s.starts_with("bets ")
        || s.starts_with("raises ")
        || s.starts_with("shows [")
        || s.starts_with("shows ")
        || s == "mucks"
        || s.starts_with("mucks ")
        || s.starts_with("collected ")
}

fn extract_winamax_hand_id(header: &str) -> Option<String> {
    let pos = header.find("HandId: #").or_else(|| header.find("HandId:#"))?;
    let rest = header[pos..].split('#').nth(1)?;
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

fn extract_winamax_tour_id(table_name: &str) -> Option<String> {
    // Scan all `(...)` groups from right to left and take the first purely numeric tournament ID
    // (e.g. `'AFTER WORK(512034707)#0001 (6-max)'` -> `512034707`, ignoring `(6-max)` / `(KO)`).
    let mut end = table_name.len();
    while let Some(open) = table_name[..end].rfind('(') {
        let after = &table_name[open + 1..end];
        if let Some(close) = after.find(')') {
            let id = after[..close].trim();
            if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                return Some(id.to_string());
            }
        }
        end = open;
    }
    None
}

fn parse_winamax_seat_line(line: &str) -> Option<(RawSeat, bool, bool)> {
    let rest = line.strip_prefix("Seat ")?;
    let colon = rest.find(':')?;
    let seat_no = rest[..colon].trim().parse::<u8>().ok()?;
    if seat_no == 0 || seat_no >= 32 {
        return None;
    }
    let after_colon = &rest[colon + 1..];
    let open = after_colon.rfind('(')?;
    let close = after_colon[open + 1..].find(')')? + open + 1;
    let raw_name = after_colon[..open].trim();
    let player_name = if raw_name.is_empty() {
        format!("__EMPTY_SEAT_{seat_no}")
    } else {
        raw_name.to_string()
    };
    let inside = &after_colon[open + 1..close];
    let (stack_tok, bounty_part) = split_stack_bounty(inside);
    let stack_tok = stack_tok.trim();
    let stack_has_currency = slice_has_currency_marker(stack_tok);
    let starting_stack = parse_units(stack_tok)?;
    let mut bounty: Units = 0;
    let mut saw_bounty = false;
    if let Some(b_part) = bounty_part {
        let b_lo = b_part.to_ascii_lowercase();
        if b_lo.contains("bounty") {
            saw_bounty = true;
            // Only store numeric bounty when currency symbol (€/$) is present;
            // 2021 Winamax KO hands sometimes printed stack == bounty without €!
            if b_part.contains('€') || b_part.contains('$') {
                let tok = b_part
                    .trim()
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if let Some(u) = parse_units(tok) {
                    bounty = u;
                }
            }
        }
    }
    let tail_lo = after_colon[close + 1..].to_ascii_lowercase();
    let is_sitting_out = tail_lo.contains("sitting out") || tail_lo.contains("out of hand");
    Some((
        RawSeat {
            seat_no,
            player_name,
            starting_stack,
            bounty,
            hole_cards: HoleCards::EMPTY,
            is_hero: false,
            is_sitting_out,
            showed_hand: false,
            mucked_hand: false,
        },
        saw_bounty,
        stack_has_currency,
    ))
}
