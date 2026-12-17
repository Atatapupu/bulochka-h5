use crate::group_a::ps_common::{
    build_exact_layers_and_collected, classify_collect_pot_bucket, is_summary_monetary_line,
    parse_collect_board_idx, parse_leading_units, parse_required_collect_amount_and_validate_tail,
    parse_summary_pot_line_strict, record_collect_bucket, strip_action_keyword_ws,
    validate_reported_pot_and_buckets_with_options, CollectPotBucket, StreetProgression,
    SummaryPotLine,
};
use pd_model::pot_layers::compute_exact_pot_layers;
use crate::group_b::common::{
    compute_put_and_returned, deduct_proportionally, default_sentinel_stack, detect_currency,
    detect_game_type, extract_summary_won_amount, infer_uncalled_if_needed,
    match_player_prefix_if, parse_blinds_paren, parse_button_seat, parse_cards_in_brackets,
    parse_level, parse_ps_like_hand, parse_table_max, parse_timestamp_utc, table_has_prefix,
    PsLikeOptions,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use crate::tournament_meta::{
    detect_tournament_format_canonical, parse_tournament_buyin, ParsedBuyin,
};
use crate::RoomParser;
use pd_model::{
    parse_units, ActionKind, BoardSet, GameFormat, HoleCards, QuarantineReason, RawEvent,
    RawParsedHand, RawSeat, Room, Street, Units,
};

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
    let (mut sb_units, mut bb_units, mut ante_units) = if let Some(b) = parse_blinds_paren(header) {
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
    let mut splash_fee_units: Units = 0;
    let mut jackpot_units: Units = 0;
    let mut total_pot_reported: Option<Units> = None;
    let mut summary_pot = SummaryPotLine::default();
    let mut summary_monetary_buf = String::new();
    let mut has_action_collect = false;
    let mut summary_collects: Vec<(u8, Units)> = Vec::new();
    let mut raw_collect_buckets: Vec<CollectPotBucket> = Vec::new();
    let mut pot_snapshots: Vec<WpnPotSnapshot> = Vec::new();
    let mut cur_snapshot: Option<WpnPotSnapshot> = None;
    let mut summary_seat_nos: HashSet<u8> = HashSet::new();
    let mut seat_had_activity = vec![false; seats.len()];
    let mut saw_flop_seats: HashSet<u8> = HashSet::new();
    let mut blank_seat_no: Option<u8> = seats
        .iter()
        .find(|s| s.player_name.starts_with("__EMPTY_SEAT_"))
        .map(|s| s.seat_no);
    let mut parse_street_put: Vec<Units> = vec![0; seats.len()];
    let mut parse_folded: Vec<bool> = vec![false; seats.len()];
    let mut merged_side_sweeps: Vec<(usize, Units)> = Vec::new();
    let mut merged_side_collects: Vec<(u8, Units)> = Vec::new();
    let mut cur_orig_seen_parse: usize = 0;

    for &raw_line in &lines[body_start..] {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with("*** SUMMARY ***") {
            if let Some(done) = cur_snapshot.take() {
                finalize_wpn_pot_snapshot(done, &mut pot_snapshots, &mut last_pot_state_rake)?;
            }
            in_summary = true;
            continue;
        }

        if in_summary {
            parse_wpn_summary_line(
                line,
                &mut seats,
                &mut boards,
                &mut is_rit,
                &mut summary_monetary_buf,
                &mut summary_collects,
                &mut summary_seat_nos,
                &mut seat_had_activity,
            )?;
            continue;
        }

        // Capture & strictly validate WPN body pot lines (`Main pot $X | Rake $Y` / `Side pot(n) $X | Rake $Y`)
        let norm_body = pd_model::pot_layers::normalize_summary_ws(line);
        let clean_cont = norm_body.trim().trim_start_matches('|').trim();
        let body_is_non_player = crate::group_b::common::match_player_prefix_if(
            line,
            &names_desc,
            looks_like_wpn_player_action,
        )
        .is_none();
        let is_body_pot_layer = body_is_non_player
            && ((clean_cont
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case("main pot"))
                && clean_cont
                    .as_bytes()
                    .get(8)
                    .is_none_or(|b| *b == b' ' || *b == b':'))
                || clean_cont
                    .get(..8)
                    .is_some_and(|p| p.eq_ignore_ascii_case("side pot")));
        if is_body_pot_layer {
            let has_decision_so_far = events.iter().any(|e| e.action.is_decision());
            if let Some(cur) = cur_snapshot.as_ref() {
                if cur.orig_ev_count != events.len() || cur.street != current_street {
                    if let Some(done) = cur_snapshot.take() {
                        finalize_wpn_pot_snapshot(done, &mut pot_snapshots, &mut last_pot_state_rake)?;
                    }
                }
            }
            let snap = cur_snapshot.get_or_insert_with(|| WpnPotSnapshot {
                orig_ev_count: events.len(),
                street: current_street,
                has_decision_so_far,
                main_pot: None,
                side_pots: BTreeMap::new(),
                next_seq_side: 1,
                rake_sum: 0,
                jackpot_sum: 0,
            });
            absorb_wpn_body_pot_line(clean_cont, snap)?;
            continue;
        }
        if body_is_non_player && is_summary_monetary_line(clean_cont) {
            if let Some(snap) = cur_snapshot.as_mut() {
                absorb_wpn_body_pot_line(clean_cont, snap)?;
                continue;
            }
            let sp = parse_summary_pot_line_strict(clean_cont);
            if let Some(err) = sp.first_error() {
                return Err(QuarantineReason::ParseError(err));
            }
            return Err(QuarantineReason::ParseError(format!(
                "unexpected monetary summary line in hand body: `{line}`"
            )));
        }
        if let Some(done) = cur_snapshot.take() {
            finalize_wpn_pot_snapshot(done, &mut pot_snapshots, &mut last_pot_state_rake)?;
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
                parse_street_put.fill(0);
            } else if line.starts_with("*** FIRST TURN ***") || line.starts_with("*** TURN 1 ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::Turn, &cards, &mut boards)?;
                current_street = Street::Turn;
                parse_street_put.fill(0);
            } else if line.starts_with("*** SECOND TURN ***") || line.starts_with("*** TURN 2 ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(1, Street::Turn, &cards, &mut boards)?;
            } else if line.starts_with("*** TURN ***") {
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::Turn, &cards, &mut boards)?;
                current_street = Street::Turn;
                parse_street_put.fill(0);
            } else if line.starts_with("*** FIRST RIVER ***") || line.starts_with("*** RIVER 1 ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::River, &cards, &mut boards)?;
                current_street = Street::River;
                parse_street_put.fill(0);
            } else if line.starts_with("*** SECOND RIVER ***") || line.starts_with("*** RIVER 2 ***") {
                is_rit = true;
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(1, Street::River, &cards, &mut boards)?;
            } else if line.starts_with("*** RIVER ***") {
                let cards = parse_cards_in_brackets(line);
                street_prog.apply_street_board(0, Street::River, &cards, &mut boards)?;
                current_street = Street::River;
                parse_street_put.fill(0);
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
                            let p_put = parse_street_put[sidx];
                            let max_all_other = parse_street_put
                                .iter()
                                .enumerate()
                                .filter(|&(j, _)| j != sidx)
                                .map(|(_, &v)| v)
                                .max()
                                .unwrap_or(0);
                            let max_alive_other = parse_street_put
                                .iter()
                                .enumerate()
                                .filter(|&(j, _)| j != sidx && !parse_folded[j])
                                .map(|(_, &v)| v)
                                .max()
                                .unwrap_or(0);
                            let true_uncalled = (p_put - max_all_other).max(0);
                            let side_sweep = amt - true_uncalled;
                            let folded_excess: Units = parse_street_put
                                .iter()
                                .enumerate()
                                .filter(|&(j, _)| j != sidx && parse_folded[j])
                                .map(|(_, &v)| (v - max_alive_other).max(0))
                                .sum();
                            let p_matched_above_alive =
                                (p_put.min(max_all_other) - max_alive_other).max(0);
                            if p_put > 0
                                && seats[sidx].starting_stack > 0
                                && side_sweep > 0
                                && folded_excess > 0
                                && p_matched_above_alive > 0
                                && side_sweep == folded_excess + p_matched_above_alive
                            {
                                // WPN sweeps uncontested folded side-pot chips into `Uncalled bet (X)`
                                // when an opponent folds between an all-in and a covering raiser.
                                if true_uncalled > 0 {
                                    events.push(RawEvent::simple(
                                        sno,
                                        current_street,
                                        ActionKind::UncalledReturn,
                                        true_uncalled,
                                    ));
                                    cur_orig_seen_parse += 1;
                                }
                                merged_side_sweeps.push((cur_orig_seen_parse, side_sweep));
                                merged_side_collects.push((sno, side_sweep));
                                continue;
                            }
                        }
                        events.push(RawEvent::simple(
                            sno,
                            current_street,
                            ActionKind::UncalledReturn,
                            amt,
                        ));
                        cur_orig_seen_parse += 1;
                    }
                }
            }
            continue;
        }

        // Match player action line (longest name with a valid WPN verb suffix first, or blank-nick action)
        let matched = match_player_prefix_if(line, &names_desc, looks_like_wpn_player_action).or_else(|| {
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
            &mut raw_collect_buckets,
            &mut seats[sidx],
        )? {
            if !ev_list.is_empty() {
                seat_had_activity[sidx] = true;
                if matches!(current_street, Street::Flop | Street::Turn | Street::River) {
                    saw_flop_seats.insert(sno);
                }
                for ev in &ev_list {
                    cur_orig_seen_parse += 1;
                    match ev.action {
                        ActionKind::Fold => parse_folded[sidx] = true,
                        ActionKind::PostSb
                        | ActionKind::PostBb
                        | ActionKind::PostStraddle
                        | ActionKind::PostAutoAllin
                        | ActionKind::Call
                        | ActionKind::Bet => {
                            parse_street_put[sidx] =
                                parse_street_put[sidx].saturating_add(ev.amount.max(0));
                        }
                        ActionKind::Raise | ActionKind::AllIn => {
                            let add = if ev.is_raise_to {
                                (ev.amount - parse_street_put[sidx]).max(0)
                            } else {
                                ev.amount.max(0)
                            };
                            parse_street_put[sidx] = parse_street_put[sidx].saturating_add(add);
                        }
                        _ => {}
                    }
                }
            }
            events.extend(ev_list);
        }
    }

    if let Some(done) = cur_snapshot.take() {
        finalize_wpn_pot_snapshot(done, &mut pot_snapshots, &mut last_pot_state_rake)?;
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

    // Synthesize `Collect` from Summary if action zone had none, or record pre-adjustment
    // action totals per seat so contradictory summary winnings fail closed (`R14-P1-10`).
    let mut raw_action_by_seat: HashMap<u8, i128> = HashMap::new();
    for ev in &events {
        if ev.action == ActionKind::Collect && ev.amount > 0 {
            *raw_action_by_seat.entry(ev.actor_seat).or_insert(0) += ev.amount as i128;
        }
    }
    if !has_action_collect {
        for (sno, amt) in &summary_collects {
            if *amt > 0 {
                raw_collect_buckets.push(CollectPotBucket::Untagged);
                events.push(RawEvent::simple(
                    *sno,
                    Street::Showdown,
                    ActionKind::Collect,
                    *amt,
                ));
            }
        }
    }
    for &(sno, amt) in &merged_side_collects {
        if amt > 0 {
            raw_collect_buckets.push(CollectPotBucket::Untagged);
            let mut ev = RawEvent::simple(sno, Street::Showdown, ActionKind::Collect, amt);
            ev.synthesized = true;
            events.push(ev);
        }
    }
    let merged_sweep_total: Units = merged_side_collects.iter().map(|&(_, a)| a).sum();

    // Mark blind/ante posts that exhausted a seat's known starting stack when no later decision occurred
    // (must run BEFORE `synthesize_wpn_omitted_folds` so all-in-on-post shortstacks are never folded!)
    mark_wpn_allin_on_posts(&seats, &mut events);

    // Recover MTT blind level when the hand header prints the previous level while full non-all-in
    // SB/BB posts already use the new level (`6000/12000` header vs actual `7000/14000` posts).
    if is_tournament {
        let mut sb_post: Option<Units> = None;
        let mut bb_post: Option<Units> = None;
        let mut sb_conflict = false;
        let mut bb_conflict = false;
        for ev in &events {
            if ev.street != Street::Preflop || ev.is_allin_marked || ev.amount <= 0 {
                continue;
            }
            let start_st = seats
                .iter()
                .find(|s| s.seat_no == ev.actor_seat)
                .map_or(0, |s| s.starting_stack);
            if start_st > 0 && ev.amount >= start_st {
                continue;
            }
            match ev.action {
                ActionKind::PostSb => match sb_post {
                    None => sb_post = Some(ev.amount),
                    Some(prev) if prev != ev.amount => sb_conflict = true,
                    _ => {}
                },
                ActionKind::PostBb => match bb_post {
                    None => bb_post = Some(ev.amount),
                    Some(prev) if prev != ev.amount => bb_conflict = true,
                    _ => {}
                },
                _ => {}
            }
        }
        if !sb_conflict && !bb_conflict {
            if let (Some(psb), Some(pbb)) = (sb_post, bb_post) {
                if psb > 0
                    && pbb > psb
                    && pbb <= psb.saturating_mul(4)
                    && (psb, pbb) != (sb_units, bb_units)
                {
                    sb_units = psb;
                    bb_units = pbb;
                }
            }
        }
    }

    synthesize_wpn_omitted_folds(&seats, button_seat, &saw_flop_seats, &mut events);

    // Repair mined negative / slightly clipped stacks (e.g. KingsHands `$-1.99` or `$0.49` posting `$0.50`)
    repair_wpn_mined_stacks(
        &mut seats,
        &events,
        bb_units,
        boards.lens[0].max(boards.lens[1]),
    );

    if !summary_monetary_buf.is_empty() {
        let strict = parse_summary_pot_line_strict(&summary_monetary_buf);
        total_pot_reported = strict.total_pot.as_ref().and_then(|r| r.as_ref().ok().copied());
        rake_units = strict.rake;
        splash_fee_units = strict.splash_fee;
        jackpot_units = strict.jackpot;
        summary_pot = strict;
    }
    if let Some(err_msg) = summary_pot.first_error() {
        return Err(QuarantineReason::ParseError(err_msg));
    }

    let summary_had_explicit_rake = summary_pot.has_explicit_rake;
    let (pre_put, _, _) = compute_put_and_returned(&seats, &events)?;
    let (pre_layers, _) = build_exact_layers_and_collected(&seats, &events, &pre_put)?;
    let has_multi_pot_layers =
        pre_layers.len() > 1 || pot_snapshots.iter().any(|s| !s.side_pots.is_empty());

    // Enforce WPN Gross-vs-Net rake reconciliation & prefer exact showdown per-pot rake sum
    // when Summary `Rake` was corrupted on side-pot hands.
    let total_fees_extra_i = (splash_fee_units as i128) + (jackpot_units as i128);
    if total_fees_extra_i < 0 || total_fees_extra_i > i64::MAX as i128 {
        return Err(QuarantineReason::ParseError("aggregate fee overflow".to_string()));
    }
    let needs_missing_uncalled = reconcile_wpn_gross_collects(
        &seats,
        &mut events,
        &mut rake_units,
        last_pot_state_rake,
        total_fees_extra_i as Units,
        bb_units,
        is_tournament,
        summary_had_explicit_rake,
        has_multi_pot_layers,
    )?;
    let total_fees_i: i128 = (rake_units as i128) + total_fees_extra_i;
    if total_fees_i < 0 || total_fees_i > i64::MAX as i128 {
        return Err(QuarantineReason::ParseError("aggregate fee overflow".to_string()));
    }
    let inferred_uncalled_idx = if needs_missing_uncalled {
        let before_len = events.len();
        infer_uncalled_if_needed(
            &seats,
            &mut events,
            total_fees_i as Units,
            bb_units,
        );
        if events.len() > before_len {
            let post_bet_pos = events
                .iter()
                .position(|e| {
                    matches!(
                        e.action,
                        ActionKind::Collect | ActionKind::CashOut | ActionKind::Show | ActionKind::Muck
                    )
                })
                .unwrap_or(events.len());
            post_bet_pos
                .checked_sub(1)
                .filter(|&idx| events[idx].action == ActionKind::UncalledReturn)
        } else {
            None
        }
    } else {
        None
    };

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

    let chip_tolerance = format.chip_tolerance(bb_units);
    if has_action_collect && !summary_collects.is_empty() {
        let mut sum_by_seat: HashMap<u8, i128> = HashMap::new();
        for &(sno, amt) in &summary_collects {
            if amt >= 0 {
                *sum_by_seat.entry(sno).or_insert(0) += amt as i128;
            }
        }
        let mut net_by_seat: HashMap<u8, i128> = HashMap::new();
        for ev in &events {
            if ev.action == ActionKind::Collect && ev.amount > 0 && !ev.synthesized {
                *net_by_seat.entry(ev.actor_seat).or_insert(0) += ev.amount as i128;
            }
        }
        let tol = 0i128;
        for (sno, sum_amt) in sum_by_seat {
            let raw_amt = raw_action_by_seat.get(&sno).copied().unwrap_or(0);
            let net_amt = net_by_seat.get(&sno).copied().unwrap_or(0);
            let d_raw = (sum_amt - raw_amt).abs();
            let d_net = (sum_amt - net_amt).abs();
            if d_raw.min(d_net) > tol {
                return Err(QuarantineReason::ChipImbalance {
                    imbalance_units: d_raw.min(d_net).clamp(1, i64::MAX as i128) as Units,
                    bb_units,
                });
            }
        }
    }
    validate_wpn_pot_snapshots(
        &seats,
        &events,
        &pot_snapshots,
        &merged_side_sweeps,
        inferred_uncalled_idx,
        rake_units,
        total_fees_extra_i as Units,
        chip_tolerance,
        bb_units,
    )?;

    let (put_per_seat, total_put_in, total_returned) = compute_put_and_returned(&seats, &events)?;
    let (exact_layers, collected_by_seat) =
        build_exact_layers_and_collected(&seats, &events, &put_per_seat)?;
    let mut collect_buckets: Vec<((u8, CollectPotBucket), Units, u32)> = Vec::new();
    let mut seat_collects: Vec<(u8, CollectPotBucket, usize, Units)> = Vec::new();
    let mut bucket_cursor = 0usize;
    for ev in &events {
        if ev.action != ActionKind::Collect {
            continue;
        }
        let bucket = raw_collect_buckets
            .get(bucket_cursor)
            .copied()
            .unwrap_or(CollectPotBucket::Untagged);
        bucket_cursor += 1;
        if ev.amount > 0 {
            if let Some(sidx) = seats.iter().position(|s| s.seat_no == ev.actor_seat) {
                record_collect_bucket(&mut collect_buckets, ev.board_idx, bucket, ev.amount, sidx)?;
                seat_collects.push((ev.board_idx, bucket, sidx, ev.amount));
            }
        }
    }
    let nlh_ctx = pd_model::pot_layers::compute_nlh_showdown_context(
        game_type,
        &seats,
        &boards,
        is_rit || boards.lens[1] > 0,
    );
    let mut eff_summary_pot = summary_pot.clone();
    if merged_sweep_total > 0 {
        if let Some(Ok(rep)) = eff_summary_pot.total_pot {
            let expected_no_sweep = (total_put_in - total_returned - merged_sweep_total) as i128;
            if (rep as i128 - expected_no_sweep).abs() <= chip_tolerance as i128
                || (rep as i128 - (expected_no_sweep - rake_units as i128)).abs()
                    <= chip_tolerance as i128
            {
                eff_summary_pot.total_pot = None;
            }
        }
    }
    validate_reported_pot_and_buckets_with_options(
        &eff_summary_pot,
        &exact_layers,
        &collected_by_seat,
        total_put_in - total_returned,
        rake_units,
        splash_fee_units,
        jackpot_units,
        0,
        is_rit,
        boards.lens[1] > 0,
        chip_tolerance,
        currency == pd_model::Currency::Chips,
        bb_units,
        &collect_buckets,
        &seat_collects,
        nlh_ctx.as_ref().map(|c| c.ranks.as_slice()),
        nlh_ctx.as_ref(),
        false,
        true,
        true,
    )?;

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
        splash_fee_units,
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
        // A date contains two slashes. Looking for year substrings also
        // discards legitimate stakes such as $101/$202 in compact exports.
        if let Some((small, big)) = s.split_once('/')
            && !big.contains('/')
            && let (Some(sb), Some(bb)) = (parse_units(small), parse_units(big))
            && bb > 0
        {
            return Some((sb, bb, 0));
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
    let norm = pd_model::pot_layers::normalize_summary_ws(s);
    let t = norm.trim_start();
    t.starts_with("posts ")
        || t == "folds"
        || t.starts_with("folds ")
        || t == "checks"
        || t.starts_with("checks ")
        || t.starts_with("calls ")
        || t.starts_with("bets ")
        || t.starts_with("raises ")
        || t.starts_with("shows ")
        || t == "mucks"
        || t.starts_with("mucks ")
        || t.starts_with("collected ")
}

fn looks_like_wpn_player_action(rest: &str) -> bool {
    let norm = pd_model::pot_layers::normalize_summary_ws(rest);
    let s = norm.trim_start().trim_start_matches(':').trim_start();
    starts_with_wpn_verb(s)
        || s == "does not show"
        || s.starts_with("does not show")
        || s.starts_with("sits out")
        || s.starts_with("waits for")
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
    raw_collect_buckets: &mut Vec<CollectPotBucket>,
    seat: &mut RawSeat,
) -> Result<Option<Vec<RawEvent>>, QuarantineReason> {
    let clean_norm = pd_model::pot_layers::normalize_summary_ws(rest);
    let clean = clean_norm.trim();
    if let Some(after) = strip_action_keyword_ws(clean, "collected") {
        let (amt, _) =
            parse_required_collect_amount_and_validate_tail(after, "wpn collected")?;
        *has_action_collect = true;
        let is_side_pot = pd_model::pot_layers::contains_side_pot_kw(after);
        let board_idx =
            parse_collect_board_idx(after, showdown_board_idx, is_rit, is_side_pot, false)?;
        let mut ev = RawEvent::simple(sno, Street::Showdown, ActionKind::Collect, amt);
        ev.board_idx = board_idx;
        raw_collect_buckets.push(classify_collect_pot_bucket(after)?);
        return Ok(Some(vec![ev]));
    }
    Ok(parse_wpn_action_inner(
        sno,
        street,
        clean,
        sb_units,
        bb_units,
        ante_units,
        has_action_collect,
        seat,
    ))
}

#[allow(clippy::too_many_arguments)]
fn parse_wpn_action_inner(
    sno: u8,
    street: Street,
    rest: &str,
    sb_units: Units,
    bb_units: Units,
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
        let amt = parse_leading_units(after)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Call, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean.strip_prefix("bets ") {
        let amt = parse_leading_units(after)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Bet, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean.strip_prefix("raises ") {
        if let Some(target) = after.strip_prefix("to ")
            .or_else(|| after.split_once(" to ").map(|(_, target)| target))
        {
            let to_amt = parse_leading_units(target)?;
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
        let amt = parse_leading_units(after)?;
        let mut ev = RawEvent::simple(sno, street, ActionKind::Raise, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean
        .strip_prefix("posts ante ")
        .or_else(|| clean.strip_prefix("posts the ante "))
    {
        let amt = parse_leading_units(after)?;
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
        let amt = parse_leading_units(after)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostSb, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean
        .strip_prefix("posts the big blind ")
        .or_else(|| clean.strip_prefix("posts big blind "))
    {
        let amt = parse_leading_units(after)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostBb, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean.strip_prefix("posts dead blind ") {
        let amt = parse_leading_units(after)?;
        let mut ev = RawEvent::simple(sno, Street::Preflop, ActionKind::PostDead, amt);
        ev.is_allin_marked = is_allin;
        return Some(vec![ev]);
    }
    if let Some(after) = clean.strip_prefix("posts dead ") {
        let amt = parse_leading_units(after)?;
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
        let amt = parse_leading_units(after)?;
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
    None
}

#[allow(clippy::too_many_arguments)]
fn parse_wpn_summary_line(
    line: &str,
    seats: &mut [RawSeat],
    boards: &mut BoardSet,
    is_rit: &mut bool,
    summary_monetary_buf: &mut String,
    summary_collects: &mut Vec<(u8, Units)>,
    summary_seat_nos: &mut HashSet<u8>,
    seat_had_activity: &mut [bool],
) -> Result<(), QuarantineReason> {
    if is_summary_monetary_line(line) {
        if !summary_monetary_buf.is_empty() {
            summary_monetary_buf.push('\n');
        }
        summary_monetary_buf.push_str(line);
        return Ok(());
    }

    if line.starts_with("Board 1 [") || line.starts_with("Board [") {
        if boards.lens[0] == 0 {
            let cards = parse_cards_in_brackets(line);
            if !cards.is_empty() {
                boards.set_board(0, &cards);
            }
        }
        return Ok(());
    }
    if line.starts_with("Board 2 [") {
        *is_rit = true;
        if boards.lens[1] == 0 {
            let cards = parse_cards_in_brackets(line);
            if !cards.is_empty() {
                boards.set_board(1, &cards);
            }
        }
        return Ok(());
    }

    if let Some((sno, tail)) = crate::group_b::common::parse_summary_seat_header(line)? {
        let seat_opt = seats.iter().find(|s| s.seat_no == sno);
        let target_tail = match seat_opt {
            None => {
                if extract_summary_won_amount(tail)?.is_some()
                    || tail.contains(" showed [")
                    || tail.contains(" mucked [")
                {
                    return Err(QuarantineReason::ParseError(format!(
                        "WPN summary references unknown Seat {sno}"
                    )));
                }
                None
            }
            Some(seat) if seat.player_name.starts_with("__EMPTY_SEAT_") => Some(tail),
            Some(_) => {
                let matched = crate::group_b::common::strip_summary_seat_player_name(
                    tail,
                    sno,
                    seats,
                );
                if matched.is_none()
                    && (extract_summary_won_amount(tail)?.is_some()
                        || tail.contains(" showed [")
                        || tail.contains(" mucked ["))
                {
                    return Err(QuarantineReason::ParseError(format!(
                        "WPN summary player name mismatch on Seat {sno}"
                    )));
                }
                matched
            }
        };
        let Some(t) = target_tail else {
            return Ok(());
        };
        let t_lo = t.to_ascii_lowercase();
        if t_lo.contains("sitting out") {
            if let Some(seat) = seats.iter_mut().find(|s| s.seat_no == sno) {
                seat.is_sitting_out = true;
            }
        } else {
            summary_seat_nos.insert(sno);
        }
        if let Some(spos) = t.find("showed [") {
            let after = &t[spos + 7..];
            if let Some(close) = after.find(']') {
                let cards = parse_cards_in_brackets(&after[..=close]);
                if !cards.is_empty() {
                    if let Some((sidx, seat)) =
                        seats.iter_mut().enumerate().find(|(_, s)| s.seat_no == sno)
                    {
                        if seat.hole_cards.is_empty() {
                            seat.hole_cards = HoleCards::from_slice(&cards);
                        }
                        seat.showed_hand = true;
                        seat_had_activity[sidx] = true;
                    }
                }
            }
        } else if let Some(mpos) = t.find("mucked [") {
            let after = &t[mpos + 7..];
            if let Some(close) = after.find(']') {
                let cards = parse_cards_in_brackets(&after[..=close]);
                if let Some((sidx, seat)) =
                    seats.iter_mut().enumerate().find(|(_, s)| s.seat_no == sno)
                {
                    if !cards.is_empty() && seat.hole_cards.is_empty() {
                        seat.hole_cards = HoleCards::from_slice(&cards);
                    }
                    seat.mucked_hand = true;
                    seat_had_activity[sidx] = true;
                }
            }
        } else if t.contains("mucked") {
            if let Some((sidx, seat)) =
                seats.iter_mut().enumerate().find(|(_, s)| s.seat_no == sno)
            {
                seat.mucked_hand = true;
                seat_had_activity[sidx] = true;
            }
        }
        if let Some(amt) = extract_summary_won_amount(t)? {
            if amt < 0 {
                return Err(QuarantineReason::ParseError(format!(
                    "WPN negative summary won amount on Seat {sno}"
                )));
            }
            if amt > 0 {
                if let Some(sidx) = seats.iter().position(|s| s.seat_no == sno) {
                    seat_had_activity[sidx] = true;
                }
            }
            summary_collects.push((sno, amt));
        }
    }
    Ok(())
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

struct WpnPotSnapshot {
    orig_ev_count: usize,
    street: Street,
    has_decision_so_far: bool,
    main_pot: Option<Units>,
    side_pots: BTreeMap<u8, Units>,
    next_seq_side: u8,
    rake_sum: i128,
    jackpot_sum: i128,
}

fn parse_single_wpn_side_pot_line(line: &str) -> Option<(Option<u8>, Units)> {
    let first_seg = line.split('|').next()?.trim();
    let after = first_seg
        .get("side pot".len()..)
        .filter(|_| first_seg.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("side pot")))?;
    let after_ws = after.trim_start();
    let paren_src = after_ws.starts_with('(').then_some(after_ws);
    let hyphen_src = after.starts_with('-').then_some(after);
    if let Some(src) = paren_src.or(hyphen_src) {
        let delim = src.as_bytes()[0] as char;
        let rest_delim = &src[1..];
        let digits: String = rest_delim.chars().take_while(|c| c.is_ascii_digit()).collect();
        let idx = digits.parse::<u8>().ok().filter(|&n| n > 0)?;
        let mut rem = &rest_delim[digits.len()..];
        if delim == '(' {
            rem = rem.strip_prefix(')')?;
        }
        let amt = parse_leading_units(rem)?;
        Some((Some(idx), amt))
    } else {
        let trimmed = after.trim_start();
        let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() && trimmed[digits.len()..].starts_with(char::is_whitespace) {
            if let Some(idx) = digits.parse::<u8>().ok().filter(|&n| n > 0) {
                if let Some(amt) = parse_leading_units(&trimmed[digits.len()..]) {
                    return Some((Some(idx), amt));
                }
            }
        }
        let amt = parse_leading_units(trimmed)?;
        Some((None, amt))
    }
}

fn absorb_wpn_body_pot_line(line: &str, snap: &mut WpnPotSnapshot) -> Result<(), QuarantineReason> {
    let sp = parse_summary_pot_line_strict(line);
    if sp.total_pot.is_some() {
        return Err(QuarantineReason::ParseError(
            "unexpected Total pot declaration in hand body".to_string(),
        ));
    }
    if let Some(err) = sp.main_pot_error.or(sp.fee_error).or(sp.negative_rake_error) {
        return Err(QuarantineReason::ParseError(err));
    }
    if sp.rake < 0 || sp.jackpot < 0 || sp.splash_fee < 0 {
        return Err(QuarantineReason::ParseError("negative fee in body pot line".to_string()));
    }
    if let Some(mp) = sp.main_pot {
        if snap.main_pot.is_some() {
            return Err(QuarantineReason::ParseError("duplicate Main pot declaration".to_string()));
        }
        snap.main_pot = Some(mp);
    }
    let norm_line = pd_model::pot_layers::normalize_summary_ws(line);
    if let Some(err) = sp.side_pots_error {
        // Continuation `Side pot-k ... | Side pot-(k+1) ...` (k >= 2) fails per-line 1-based contiguity.
        if norm_line
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("side pot"))
            && err.starts_with("non-contiguous Side pot index ")
            && snap.next_seq_side >= 2
        {
            let mut synth = String::new();
            for prev_idx in 1..snap.next_seq_side {
                if !synth.is_empty() {
                    synth.push_str(" | ");
                }
                synth.push_str(&format!("Side pot-{prev_idx} $0"));
            }
            if !synth.is_empty() {
                synth.push_str(" | ");
            }
            synth.push_str(&norm_line);
            let sp2 = parse_summary_pot_line_strict(&synth);
            if let Some(e2) = sp2
                .side_pots_error
                .or(sp2.main_pot_error)
                .or(sp2.fee_error)
                .or(sp2.negative_rake_error)
            {
                return Err(QuarantineReason::ParseError(e2));
            }
            let skip_n = (snap.next_seq_side - 1) as usize;
            if sp2.side_pots.len() <= skip_n {
                return Err(QuarantineReason::ParseError(err));
            }
            for amt in sp2.side_pots.into_iter().skip(skip_n) {
                let idx = snap.next_seq_side;
                if amt < 0 {
                    return Err(QuarantineReason::ParseError(format!(
                        "negative Side pot {idx} amount"
                    )));
                }
                snap.next_seq_side = snap.next_seq_side.saturating_add(1);
                if snap.side_pots.insert(idx, amt).is_some() {
                    return Err(QuarantineReason::ParseError(format!(
                        "duplicate Side pot {idx}"
                    )));
                }
            }
        } else {
            return Err(QuarantineReason::ParseError(err));
        }
    } else if !sp.side_pots.is_empty() {
        let first_explicit_idx = norm_line
            .to_ascii_lowercase()
            .find("side pot")
            .and_then(|pos| parse_single_wpn_side_pot_line(&norm_line[pos..]))
            .and_then(|(idx, _)| idx);
        let start_idx = first_explicit_idx.unwrap_or(snap.next_seq_side);
        for (offset, amt) in sp.side_pots.into_iter().enumerate() {
            let idx = start_idx
                .checked_add(offset as u8)
                .ok_or_else(|| QuarantineReason::ParseError("side pot index overflow".to_string()))?;
            if amt < 0 {
                return Err(QuarantineReason::ParseError(format!(
                    "negative Side pot {idx} amount"
                )));
            }
            if snap.side_pots.insert(idx, amt).is_some() {
                return Err(QuarantineReason::ParseError(format!(
                    "duplicate Side pot {idx}"
                )));
            }
            snap.next_seq_side = snap.next_seq_side.max(idx.saturating_add(1));
        }
    }
    snap.rake_sum = snap
        .rake_sum
        .checked_add(sp.rake as i128)
        .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
    snap.jackpot_sum = snap
        .jackpot_sum
        .checked_add((sp.jackpot as i128) + (sp.splash_fee as i128))
        .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
    Ok(())
}

fn finalize_wpn_pot_snapshot(
    snap: WpnPotSnapshot,
    out: &mut Vec<WpnPotSnapshot>,
    last_pot_state_rake: &mut Units,
) -> Result<(), QuarantineReason> {
    if !snap.side_pots.is_empty() {
        let mut expected = 1u8;
        for &k in snap.side_pots.keys() {
            if k != expected {
                return Err(QuarantineReason::ParseError(format!(
                    "non-contiguous Side pot index {k} (expected {expected})"
                )));
            }
            expected = expected.saturating_add(1);
        }
    }
    if snap.rake_sum > i64::MAX as i128 || snap.jackpot_sum > i64::MAX as i128 {
        return Err(QuarantineReason::ParseError("monetary sum overflow".to_string()));
    }
    if snap.rake_sum > 0 {
        *last_pot_state_rake = snap.rake_sum as Units;
    }
    out.push(snap);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_wpn_pot_snapshots(
    seats: &[RawSeat],
    events: &[RawEvent],
    snapshots: &[WpnPotSnapshot],
    merged_side_sweeps: &[(usize, Units)],
    inferred_uncalled_idx: Option<usize>,
    final_rake_units: Units,
    final_extra_fees_units: Units,
    chip_tolerance: Units,
    bb_units: Units,
) -> Result<(), QuarantineReason> {
    if snapshots.is_empty() {
        return Ok(());
    }
    let n = seats.len();
    let mut seat_to_idx = [0xFFu8; 32];
    for (i, s) in seats.iter().enumerate() {
        if (s.seat_no as usize) < seat_to_idx.len() {
            seat_to_idx[s.seat_no as usize] = i as u8;
        }
    }
    let mut stacks: Vec<i128> = seats.iter().map(|s| s.starting_stack.max(0) as i128).collect();
    let mut street_bet: Vec<i128> = vec![0; n];
    let mut ante_in: Vec<Units> = vec![0; n];
    let mut dead_in: Vec<Units> = vec![0; n];
    let mut total_put_seat: Vec<Units> = vec![0; n];
    let mut returned_seat: Vec<Units> = vec![0; n];
    let mut folded_mask: u32 = 0;
    let mut cur_street = Street::Preflop;
    let mut put_i: i128 = 0;
    let mut ret_i: i128 = 0;
    let mut antes_dead_i: i128 = 0;
    let mut orig_seen: usize = 0;
    let mut snap_idx = 0usize;
    let tol = chip_tolerance as i128;

    let check_snap = |snap: &WpnPotSnapshot,
                      put_v: i128,
                      ret_v: i128,
                      antes_v: i128,
                      ante_s: &[Units],
                      dead_s: &[Units],
                      put_s: &[Units],
                      ret_s: &[Units],
                      f_mask: u32|
     -> Result<(), QuarantineReason> {
        let sweep_at_snap: i128 = merged_side_sweeps
            .iter()
            .filter(|&&(ev_pos, _)| ev_pos <= snap.orig_ev_count)
            .map(|&(_, a)| a as i128)
            .sum();
        let gross = (put_v - ret_v - sweep_at_snap).max(0);
        if snap.rake_sum > (final_rake_units.max(0) as i128) + tol
            || snap.jackpot_sum > (final_extra_fees_units.max(0) as i128) + tol
            || (gross == 0 && (snap.rake_sum > 0 || snap.jackpot_sum > 0))
            || (gross > 0 && snap.rake_sum + snap.jackpot_sum > gross + tol)
        {
            return Err(QuarantineReason::ChipImbalance {
                imbalance_units: (snap.rake_sum + snap.jackpot_sum - gross.max(0))
                    .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                bb_units,
            });
        }
        let nn = n.min(32);
        let mut eff_ante = vec![0 as Units; nn];
        let mut eff_dead = vec![0 as Units; nn];
        let mut eff_live = vec![0 as Units; nn];
        for i in 0..nn {
            let net_p = (put_s[i] - ret_s[i]).max(0);
            eff_ante[i] = ante_s[i].min(net_p);
            let rem_a = (net_p - eff_ante[i]).max(0);
            eff_dead[i] = dead_s[i].min(rem_a);
            eff_live[i] = (rem_a - eff_dead[i]).max(0);
        }
        let actual_layers = compute_exact_pot_layers(nn, &eff_ante, &eff_dead, &eff_live, f_mask);
        for (&k, &side_amt) in &snap.side_pots {
            let k_idx = k as usize;
            if k_idx >= actual_layers.len() {
                return Err(QuarantineReason::ChipImbalance {
                    imbalance_units: side_amt.max(1),
                    bb_units,
                });
            }
            let layer_g = actual_layers[k_idx].gross_units as i128;
            if (side_amt as i128) > layer_g + tol {
                return Err(QuarantineReason::ChipImbalance {
                    imbalance_units: ((side_amt as i128) - layer_g)
                        .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                    bb_units,
                });
            }
        }
        let side_sum: i128 = snap.side_pots.values().map(|&v| v as i128).sum();
        if let Some(mp) = snap.main_pot {
            if !actual_layers.is_empty() {
                let main_g = actual_layers[0].gross_units as i128;
                if (mp as i128) > main_g + tol {
                    return Err(QuarantineReason::ChipImbalance {
                        imbalance_units: ((mp as i128) - main_g)
                            .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                        bb_units,
                    });
                }
                if !snap.side_pots.is_empty() && snap.side_pots.len() + 1 == actual_layers.len() {
                    let max_fee = snap.rake_sum + snap.jackpot_sum + tol;
                    if (mp as i128) + max_fee < main_g {
                        return Err(QuarantineReason::ChipImbalance {
                            imbalance_units: ((mp as i128) - main_g)
                                .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                            bb_units,
                        });
                    }
                    for (&k, &side_amt) in &snap.side_pots {
                        let lg = actual_layers[k as usize].gross_units as i128;
                        if (side_amt as i128) + max_fee < lg {
                            return Err(QuarantineReason::ChipImbalance {
                                imbalance_units: ((side_amt as i128) - lg)
                                    .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                                bb_units,
                            });
                        }
                    }
                }
            }
            let declared = (mp as i128) + side_sum;
            let matches_gross = (declared - gross).abs() <= tol
                || (declared - (gross - snap.rake_sum)).abs() <= tol
                || (declared - (gross - snap.rake_sum - snap.jackpot_sum)).abs() <= tol
                || (snap.street == Street::Preflop
                    && !snap.has_decision_so_far
                    && (declared - antes_v).abs() <= tol);
            if !matches_gross {
                return Err(QuarantineReason::ChipImbalance {
                    imbalance_units: (declared - gross)
                        .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                    bb_units,
                });
            }
        } else if side_sum > gross + tol {
            return Err(QuarantineReason::ChipImbalance {
                imbalance_units: (side_sum - gross)
                    .clamp(i64::MIN as i128, i64::MAX as i128) as Units,
                bb_units,
            });
        }
        Ok(())
    };

    while snap_idx < snapshots.len()
        && snapshots[snap_idx].orig_ev_count == 0
        && snapshots[snap_idx].street != Street::Showdown
    {
        check_snap(
            &snapshots[snap_idx],
            put_i,
            ret_i,
            antes_dead_i,
            &ante_in,
            &dead_in,
            &total_put_seat,
            &returned_seat,
            folded_mask,
        )?;
        snap_idx += 1;
    }

    for (ev_i, ev) in events.iter().enumerate() {
        let is_synth_fold = ev.synthesized && ev.action == ActionKind::Fold;
        let is_inferred_uncalled = Some(ev_i) == inferred_uncalled_idx;
        if matches!(
            ev.action,
            ActionKind::Collect | ActionKind::CashOut | ActionKind::Show | ActionKind::Muck
        ) {
            while snap_idx < snapshots.len() && snapshots[snap_idx].orig_ev_count <= orig_seen {
                check_snap(
                    &snapshots[snap_idx],
                    put_i,
                    ret_i,
                    antes_dead_i,
                    &ante_in,
                    &dead_in,
                    &total_put_seat,
                    &returned_seat,
                    folded_mask,
                )?;
                snap_idx += 1;
            }
        }
        if ev.street.is_betting_street() && ev.street != cur_street {
            cur_street = ev.street;
            street_bet.fill(0);
        }
        if let Some(&v) = seat_to_idx.get(ev.actor_seat as usize) {
            if v != 0xFF {
                let idx = v as usize;
                match ev.action {
                    ActionKind::Fold => {
                        if idx < 32 {
                            folded_mask |= 1u32 << idx;
                        }
                    }
                    ActionKind::PostAnte => {
                        let add = (ev.amount.max(0) as i128).min(stacks[idx]);
                        stacks[idx] -= add;
                        put_i += add;
                        antes_dead_i += add;
                        let add_u = add.clamp(0, i64::MAX as i128) as Units;
                        ante_in[idx] = ante_in[idx].saturating_add(add_u);
                        total_put_seat[idx] = total_put_seat[idx].saturating_add(add_u);
                    }
                    ActionKind::PostDead => {
                        let add = (ev.amount.max(0) as i128).min(stacks[idx]);
                        stacks[idx] -= add;
                        put_i += add;
                        antes_dead_i += add;
                        let add_u = add.clamp(0, i64::MAX as i128) as Units;
                        dead_in[idx] = dead_in[idx].saturating_add(add_u);
                        total_put_seat[idx] = total_put_seat[idx].saturating_add(add_u);
                    }
                    ActionKind::PostSb
                    | ActionKind::PostBb
                    | ActionKind::PostStraddle
                    | ActionKind::PostAutoAllin
                    | ActionKind::Call
                    | ActionKind::Bet => {
                        let add = (ev.amount.max(0) as i128).min(stacks[idx]);
                        stacks[idx] -= add;
                        street_bet[idx] += add;
                        put_i += add;
                        let add_u = add.clamp(0, i64::MAX as i128) as Units;
                        total_put_seat[idx] = total_put_seat[idx].saturating_add(add_u);
                    }
                    ActionKind::Raise | ActionKind::AllIn => {
                        let desired = if ev.is_raise_to {
                            ((ev.amount as i128) - street_bet[idx]).max(0)
                        } else {
                            ev.amount.max(0) as i128
                        };
                        let add = desired.min(stacks[idx]);
                        stacks[idx] -= add;
                        street_bet[idx] += add;
                        put_i += add;
                        let add_u = add.clamp(0, i64::MAX as i128) as Units;
                        total_put_seat[idx] = total_put_seat[idx].saturating_add(add_u);
                    }
                    ActionKind::UncalledReturn => {
                        let ret = ev.amount.max(0) as i128;
                        stacks[idx] += ret;
                        ret_i += ret;
                        let ret_u = ret.clamp(0, i64::MAX as i128) as Units;
                        returned_seat[idx] = returned_seat[idx].saturating_add(ret_u);
                    }
                    _ => {}
                }
            }
        }
        if !is_synth_fold && !is_inferred_uncalled {
            orig_seen += 1;
        }
        while snap_idx < snapshots.len()
            && snapshots[snap_idx].orig_ev_count == orig_seen
            && snapshots[snap_idx].street != Street::Showdown
        {
            check_snap(
                &snapshots[snap_idx],
                put_i,
                ret_i,
                antes_dead_i,
                &ante_in,
                &dead_in,
                &total_put_seat,
                &returned_seat,
                folded_mask,
            )?;
            snap_idx += 1;
        }
    }
    while snap_idx < snapshots.len() {
        check_snap(
            &snapshots[snap_idx],
            put_i,
            ret_i,
            antes_dead_i,
            &ante_in,
            &dead_in,
            &total_put_seat,
            &returned_seat,
            folded_mask,
        )?;
        snap_idx += 1;
    }
    Ok(())
}

/// Detect whether WPN reported `collected`/`won` GROSS (including rake) or NET (after rake),
/// prefer exact showdown per-pot rake sum over corrupted side-pot Summary rake when it closes balance,
/// and deduct `total_fees` proportionally whenever WPN reported GROSS.
#[allow(clippy::too_many_arguments)]
fn reconcile_wpn_gross_collects(
    seats: &[RawSeat],
    events: &mut [RawEvent],
    rake_units: &mut Units,
    last_pot_state_rake: Units,
    jackpot_units: Units,
    bb_units: Units,
    is_tournament: bool,
    summary_had_explicit_rake: bool,
    has_multi_pot_layers: bool,
) -> Result<bool, QuarantineReason> {
    let n = seats.len();
    let mut seat_to_idx = [0xFFu8; 32];
    for (i, s) in seats.iter().enumerate() {
        if (s.seat_no as usize) < seat_to_idx.len() {
            seat_to_idx[s.seat_no as usize] = i as u8;
        }
    }

    let mut stacks: Vec<i128> = seats.iter().map(|s| s.starting_stack.max(0) as i128).collect();
    let mut street_bet: Vec<i128> = vec![0; n];
    let mut cur_street = Street::Preflop;
    let mut total_put: i128 = 0;
    let mut total_ret: i128 = 0;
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
                let add = (ev.amount.max(0) as i128).min(stacks[idx]);
                stacks[idx] -= add;
                total_put += add;
            }
            ActionKind::PostSb | ActionKind::PostBb | ActionKind::PostStraddle | ActionKind::PostAutoAllin => {
                let add = (ev.amount.max(0) as i128).min(stacks[idx]);
                stacks[idx] -= add;
                street_bet[idx] += add;
                total_put += add;
            }
            ActionKind::Call | ActionKind::Bet => {
                let add = (ev.amount.max(0) as i128).min(stacks[idx]);
                stacks[idx] -= add;
                street_bet[idx] += add;
                total_put += add;
            }
            ActionKind::Raise | ActionKind::AllIn => {
                let desired = if ev.is_raise_to {
                    ((ev.amount as i128) - street_bet[idx]).max(0)
                } else {
                    ev.amount.max(0) as i128
                };
                let add = desired.min(stacks[idx]);
                stacks[idx] -= add;
                street_bet[idx] += add;
                total_put += add;
            }
            ActionKind::UncalledReturn => {
                has_uncalled = true;
                let ret = ev.amount.max(0) as i128;
                stacks[idx] += ret;
                total_ret += ret;
            }
            ActionKind::Collect | ActionKind::CashOut => {
                collects.push((ev_i, ev.amount.max(0)));
            }
            _ => {}
        }
    }

    let sum_col_i: i128 = collects.iter().map(|(_, a)| *a as i128).sum();
    let gross_pot_i = total_put - total_ret;
    if total_put > i64::MAX as i128
        || total_ret > i64::MAX as i128
        || sum_col_i > i64::MAX as i128
        || gross_pot_i < i64::MIN as i128
        || gross_pot_i > i64::MAX as i128
    {
        return Err(QuarantineReason::ParseError("monetary sum overflow".to_string()));
    }
    let sum_col = sum_col_i as Units;
    let tol = 100.max(bb_units / 100);

    // If showdown `Main pot | Rake + Side pot | Rake` closes the exact chip balance while
    // Summary's `Rake` was corrupted on side-pot hands (or omitted from Summary altogether),
    // adopt the exact pot-line rake. Never override an explicit larger Summary rake on a
    // single-pot hand (`!has_multi_pot_layers`).
    let can_replace_summary_rake = !summary_had_explicit_rake
        || (has_multi_pot_layers && *rake_units < last_pot_state_rake);
    if can_replace_summary_rake && last_pot_state_rake > 0 && last_pot_state_rake != *rake_units {
        let imb_summary = (gross_pot_i - sum_col_i - (*rake_units as i128) - (jackpot_units as i128)).abs();
        let imb_potline = (gross_pot_i - sum_col_i - (last_pot_state_rake as i128) - (jackpot_units as i128)).abs();
        if imb_potline <= tol as i128 && imb_potline < imb_summary {
            *rake_units = last_pot_state_rake;
        } else if !is_tournament
            && sum_col > 0
            && last_pot_state_rake > *rake_units
            && gross_pot_i > sum_col_i + (jackpot_units as i128)
        {
            let implied_rake_i = gross_pot_i - sum_col_i - (jackpot_units as i128);
            if implied_rake_i >= last_pot_state_rake as i128
                && implied_rake_i * 10 <= gross_pot_i
                && implied_rake_i <= i64::MAX as i128
            {
                *rake_units = implied_rake_i as Units;
            }
        }
    }

    let total_fees_i = (*rake_units as i128) + (jackpot_units as i128);
    if total_fees_i <= 0 {
        return Ok(!has_uncalled && (gross_pot_i - sum_col_i) > tol as i128);
    }

    let net_pot_i = gross_pot_i - total_fees_i;
    if net_pot_i < i64::MIN as i128 || net_pot_i > i64::MAX as i128 {
        return Err(QuarantineReason::ParseError("monetary sum overflow".to_string()));
    }

    // If sum_col is strictly closer to gross_pot than net_pot (and matches gross_pot within tol),
    // WPN reported payouts GROSS of rake — deduct total_fees proportionally!
    let diff_gross = (sum_col_i - gross_pot_i).abs();
    let diff_net = (sum_col_i - net_pot_i).abs();
    if diff_gross <= tol as i128 && diff_gross < diff_net {
        let excess = (sum_col_i - net_pot_i).max(0).min(i64::MAX as i128) as Units;
        deduct_proportionally(&mut collects, excess);
        for (ev_i, new_amt) in &collects {
            events[*ev_i].amount = *new_amt;
        }
    }

    let net_collected_i: i128 = collects.iter().map(|(_, amount)| *amount as i128).sum();
    Ok(!has_uncalled && (gross_pot_i - net_collected_i - total_fees_i) > tol as i128)
}
