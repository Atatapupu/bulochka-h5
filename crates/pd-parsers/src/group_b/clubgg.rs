use crate::group_a::ps_common::StreetProgression;
use crate::group_b::common::{
    deduct_proportionally, detect_game_type, parse_button_seat, parse_cards_in_brackets,
    parse_ps_like_hand, parse_table_max, parse_timestamp_utc, table_has_prefix, PsLikeOptions,
};
use crate::RoomParser;
use pd_model::{
    parse_units, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards, QuarantineReason,
    RawEvent, RawParsedHand, RawSeat, Room, Street, Units,
};
use std::collections::HashMap;

/// ClubGG parser supporting:
/// 1. Native ClubGG Backoffice `Hand Detail` format:
///    - PLO4 / PLO5 / PLO6 / NLH (up to 6 hole cards)
///    - `2x BOARD` dual independent boards (`*** FLOP *** #1 [...] / #2 [...]`, turn/river, per-board pots)
///    - Run It Twice (`RIT-1/2`, `RIT-2/2`) and multi-pot side pots (`Pot Idx 0/1/...`)
///    - Bomb pots (ante-only preflop straight to flop)
///    - Per-second think timings -> `time_ms`
///    - Observer/table meta events (`Enter -`, `SIT DOWN`, `BuyinChip`) emitted as `Street::Meta` `RawEvent`s
///    - Exact gross-to-net reconciliation for Rake + Bad Beat Jackpot fee
/// 2. H2N4 / converted ClubGG (`PokerStars Hand #...` + `Table 'CGG_...'`).
pub struct ClubGgParser;

impl RoomParser for ClubGgParser {
    fn room(&self) -> Room {
        Room::ClubGG
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let trimmed = raw_hand.trim_start_matches('\u{feff}');
        for line in trimmed.lines().take(6) {
            let l = line.trim();
            if l.is_empty() {
                continue;
            }
            if l == "Hand Detail"
                || l.starts_with("ROUND #")
                || (l.starts_with("====") && l.ends_with("===="))
                || l.starts_with("ClubGG Hand #")
            {
                return true;
            }
            if l.starts_with("PokerStars Hand #")
                || l.starts_with("PokerStars Game #")
                || l.starts_with("Poker Hand #")
            {
                return table_has_prefix(trimmed, "CGG_");
            }
            if l.starts_with('#') && l.contains('·') {
                return true;
            }
            break;
        }
        false
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        let trimmed = raw_hand.trim_start_matches('\u{feff}');
        let first = trimmed
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(str::trim)
            .ok_or_else(|| QuarantineReason::ParseError("empty ClubGG hand".into()))?;

        if first.starts_with("PokerStars Hand #")
            || first.starts_with("PokerStars Game #")
            || first.starts_with("Poker Hand #")
            || first.starts_with("ClubGG Hand #")
        {
            return parse_ps_like_hand(trimmed, Room::ClubGG, PsLikeOptions::default());
        }

        parse_clubgg_hand_detail(trimmed)
    }
}

#[derive(Clone, Debug)]
struct RawCollectEntry {
    event_idx: usize,
    board_idx: u8,
    pot_idx: u8,
    gross_amount: Units,
}

fn parse_clubgg_hand_detail(raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
    let lines: Vec<&str> = raw_hand
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .collect();

    let mut hand_id = String::new();
    let mut table_name = String::new();
    let mut game_type = GameType::Nlh;
    let mut table_max: u8 = 0;
    let mut button_seat: u8 = 0;
    let mut timestamp_utc: i64 = 0;
    let mut sb_units: Units = 0;
    let mut bb_units: Units = 0;
    let mut ante_units: Units = 0;
    let mut straddle_units: Units = 0;
    let mut is_two_boards = false;
    let mut is_rit = false;

    let mut seats: Vec<RawSeat> = Vec::new();
    let mut seat_no_to_idx: HashMap<u8, usize> = HashMap::new();
    let mut seat_active: Vec<bool> = Vec::new();
    let mut seat_sitout: Vec<bool> = Vec::new();
    let mut dealt_seat_indices: Vec<usize> = Vec::new();
    let mut events: Vec<RawEvent> = Vec::new();
    let mut boards = BoardSet::EMPTY;
    let mut street_prog = StreetProgression::default();

    let mut current_street = Street::Preflop;
    let mut in_summary = false;
    let mut saw_round = false;
    let mut saw_blinds = false;
    let mut saw_ante_post = false;
    let mut saw_group_ante = false;
    let mut saw_preflop_decision = false;

    // Per-second timing tracker (HH:MM:SS -> seconds of day)
    let mut last_line_ts_sec: Option<u32> = None;
    let mut prev_decision_ts_sec: Option<u32> = None;

    // Summary accounting state
    let mut total_pot_reported: Option<Units> = None;
    let mut rake_units: Units = 0;
    let mut jackpot_units: Units = 0;
    let mut cur_summary_board_idx: u8 = 0;
    let mut subpot_fees: HashMap<(u8, u8), Units> = HashMap::new(); // (board_idx, pot_idx) -> rake + bbj
    let mut collect_entries: Vec<RawCollectEntry> = Vec::new();
    let mut pending_ante_amount: Option<Units> = None;

    for &raw_line in &lines {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        // Pure timestamp line: `HH:MM:SS`
        if let Some(sec) = parse_hms_line(line) {
            last_line_ts_sec = Some(sec);
            continue;
        }

        // Separator banner `============================== 1894398830 ==============================`
        if line.starts_with("====") && line.ends_with("====") {
            if hand_id.is_empty() {
                let inner = line.trim_matches('=').trim();
                if !inner.is_empty() {
                    hand_id = inner.to_string();
                }
            }
            continue;
        }

        if line == "Hand Detail" {
            continue;
        }

        // Title line: `#1894398830 · PLO5: 40-150 (45%)` or `#1896059340 · 2x BOARD: 80-200`
        if line.starts_with('#') && line.contains('·') {
            let mut parts = line.splitn(2, '·');
            if let Some(id_part) = parts.next() {
                let id = id_part.trim().trim_start_matches('#').trim();
                if !id.is_empty() {
                    hand_id = id.to_string();
                }
            }
            if let Some(rest) = parts.next() {
                let t = rest.trim();
                if table_name.is_empty() {
                    table_name = t.to_string();
                }
                if t.to_ascii_lowercase().contains("2x board") {
                    is_two_boards = true;
                }
                let gt = detect_game_type(t);
                if gt != GameType::Nlh {
                    game_type = gt;
                }
            }
            continue;
        }

        // Observer / Meta events (can appear before ROUND #, mid-hand, or after SUMMARY!)
        if let Some(meta_ev) = parse_clubgg_observer_line(line, last_line_ts_sec) {
            events.push(meta_ev);
            continue;
        }

        // `ROUND #1894398830:  PLO5 - 2026-10-30 01:02:02`
        if let Some(after_round) = line.strip_prefix("ROUND #") {
            saw_round = true;
            if let Some(colon) = after_round.find(':') {
                let id = after_round[..colon].trim();
                if !id.is_empty() {
                    hand_id = id.to_string();
                }
                let rest = after_round[colon + 1..].trim();
                let gt = detect_game_type(rest);
                if gt != GameType::Nlh || game_type == GameType::Nlh {
                    game_type = gt;
                }
                let ts = parse_timestamp_utc(rest);
                if ts > 0 {
                    timestamp_utc = ts;
                }
            }
            continue;
        }

        // Stakes line: `PLO5, SB:0.50 BB:1.00 Ante:0.20`
        if saw_round && !in_summary && line.contains("SB:") && line.contains("BB:") {
            let gt = detect_game_type(line);
            if gt != GameType::Nlh {
                game_type = gt;
            }
            if let Some(v) = extract_kv_units(line, "SB:") {
                sb_units = v;
            }
            if let Some(v) = extract_kv_units(line, "BB:") {
                bb_units = v;
            }
            if let Some(v) = extract_kv_units(line, "Ante:") {
                ante_units = v;
            }
            continue;
        }

        // Table line: `Table:PLO5: 40-150 (45%), 6-max Seat #2 is the dealer.`
        if saw_round && !in_summary && line.starts_with("Table:") && line.contains("Seat #") {
            if let Some(m) = parse_table_max(line) {
                table_max = m;
            }
            if let Some(b) = parse_button_seat(line) {
                button_seat = b;
            }
            if let Some(after_t) = line.strip_prefix("Table:") {
                if let Some(comma) = after_t.rfind(',') {
                    let tn = after_t[..comma].trim();
                    if !tn.is_empty() {
                        table_name = tn.to_string();
                    }
                    if tn.to_ascii_lowercase().contains("2x board") {
                        is_two_boards = true;
                    }
                }
            }
            continue;
        }

        if line.starts_with("*** SUMMARY ***") {
            in_summary = true;
            cur_summary_board_idx = 0;
            continue;
        }

        if in_summary {
            parse_clubgg_summary_line(
                line,
                &mut seats,
                &mut boards,
                &mut is_rit,
                &mut is_two_boards,
                &mut total_pot_reported,
                &mut rake_units,
                &mut jackpot_units,
                &mut cur_summary_board_idx,
                &mut subpot_fees,
                &mut events,
                &mut collect_entries,
            );
            continue;
        }

        // Street markers
        if line.starts_with("*** ") {
            if line.starts_with("*** HOLE CARDS ***") {
                street_prog.on_hole_cards()?;
                current_street = Street::Preflop;
                prev_decision_ts_sec = last_line_ts_sec;
                // Emit pending group ante across all seated players if not emitted yet
                if let Some(a) = pending_ante_amount.take() {
                    saw_group_ante = true;
                    emit_group_ante(&seats, a, &mut events);
                }
            } else if line.starts_with("*** SHOW DOWN ***") || line.starts_with("*** SHOWDOWN ***") {
                street_prog.on_showdown(0)?;
                current_street = Street::Showdown;
            } else if line.starts_with("*** FLOP ***") {
                prev_decision_ts_sec = last_line_ts_sec;
                parse_clubgg_board_street(
                    line,
                    Street::Flop,
                    &mut street_prog,
                    &mut boards,
                    &mut is_two_boards,
                )?;
                current_street = Street::Flop;
            } else if line.starts_with("*** TURN ***") {
                prev_decision_ts_sec = last_line_ts_sec;
                parse_clubgg_board_street(
                    line,
                    Street::Turn,
                    &mut street_prog,
                    &mut boards,
                    &mut is_two_boards,
                )?;
                current_street = Street::Turn;
            } else if line.starts_with("*** RIVER ***") {
                prev_decision_ts_sec = last_line_ts_sec;
                parse_clubgg_board_street(
                    line,
                    Street::River,
                    &mut street_prog,
                    &mut boards,
                    &mut is_two_boards,
                )?;
                current_street = Street::River;
            }
            continue;
        }

        if !saw_round {
            continue;
        }

        // Seat line: `Seat 6 BB Princeza (101.00 in chips)` (with optional `Calltime (...)`)
        if line.starts_with("Seat ") && line.contains(" in chips)") && !line.contains(": (") {
            if let Some(seat) = parse_clubgg_seat_line(line) {
                let sidx = seats.len();
                seat_no_to_idx.insert(seat.seat_no, sidx);
                seat_active.push(false);
                seat_sitout.push(false);
                seats.push(seat);
            }
            continue;
        }

        // Group ante: `posts ante (2 player 0.20)`
        if let Some(after) = line.strip_prefix("posts ante (") {
            if let Some(close) = after.find(')') {
                let inside = &after[..close];
                if let Some(tok) = inside.split_whitespace().last() {
                    if let Some(amt) = parse_units(tok) {
                        if amt > 0 {
                            saw_ante_post = true;
                            if ante_units == 0 {
                                ante_units = amt;
                            }
                            if !seats.is_empty() {
                                saw_group_ante = true;
                                emit_group_ante(&seats, amt, &mut events);
                            } else {
                                pending_ante_amount = Some(amt);
                            }
                        }
                    }
                }
            }
            continue;
        }

        // `Dealt to Seat 6 [Ks 8c 6c 3d 2s]`
        if let Some(after) = line.strip_prefix("Dealt to Seat ") {
            let mut parts = after.splitn(2, '[');
            if let (Some(seat_tok), Some(cards_part)) = (parts.next(), parts.next()) {
                if let Ok(sno) = seat_tok.trim().parse::<u8>() {
                    let cards = parse_cards_in_brackets(&format!("[{cards_part}"));
                    if !cards.is_empty() {
                        if let Some(&sidx) = seat_no_to_idx.get(&sno) {
                            seat_active[sidx] = true;
                            seats[sidx].hole_cards = HoleCards::from_slice(&cards);
                            if !dealt_seat_indices.contains(&sidx) {
                                dealt_seat_indices.push(sidx);
                            }
                            if cards.len() == 6 {
                                game_type = GameType::Plo6;
                            } else if cards.len() == 5 && game_type == GameType::Nlh {
                                game_type = GameType::Plo5;
                            } else if cards.len() == 4 && game_type == GameType::Nlh {
                                game_type = GameType::Plo4;
                            }
                        }
                    }
                }
            }
            continue;
        }

        // Seat actions (`Seat N ...`)
        if let Some(after_seat) = line.strip_prefix("Seat ") {
            let Some((sno, rest)) = parse_leading_seat_no(after_seat) else {
                continue;
            };
            if rest.contains("SIT OUT") {
                if let Some(&sidx) = seat_no_to_idx.get(&sno) {
                    seat_sitout[sidx] = true;
                }
                continue;
            }
            // Ignore position label lines `Seat 6, BB`, equity lines `Seat 4 Ew:...`, timebank, RIT prompts
            if rest.starts_with(',')
                || rest.starts_with("Ew:")
                || rest.starts_with(": Time Bank")
                || rest.contains("Request RIT")
                || rest.contains("Accept RIT")
                || rest.contains("Decline RIT")
            {
                continue;
            }
            // Showdown / all-in reveal: `Seat 3: [Ad Ac Kd 6c 5h 3h] allin:1`
            if rest.starts_with(": [") {
                if current_street == Street::Showdown {
                    if let Some(&sidx) = seat_no_to_idx.get(&sno) {
                        seat_active[sidx] = true;
                        let cards = parse_cards_in_brackets(rest);
                        if !cards.is_empty() && seats[sidx].hole_cards.is_empty() {
                            seats[sidx].hole_cards = HoleCards::from_slice(&cards);
                        }
                        seats[sidx].showed_hand = true;
                        events.push(RawEvent::simple(sno, Street::Showdown, ActionKind::Show, 0));
                    }
                }
                continue;
            }
            // Returned uncalled bet: `Seat 2: returned 1.80`
            if let Some(ret_str) = rest.strip_prefix(": returned ") {
                if let Some(amt) = parse_units(ret_str.split_whitespace().next().unwrap_or("")) {
                    if let Some(&sidx) = seat_no_to_idx.get(&sno) {
                        seat_active[sidx] = true;
                    }
                    events.push(RawEvent::simple(
                        sno,
                        current_street,
                        ActionKind::UncalledReturn,
                        amt,
                    ));
                }
                continue;
            }

            let act = rest.trim();
            let mark_active = |seat_no_map: &HashMap<u8, usize>, flags: &mut [bool], s: u8| {
                if let Some(&sidx) = seat_no_map.get(&s) {
                    flags[sidx] = true;
                }
            };
            // Blind / ante / straddle posts
            if let Some(after_p) = act.strip_prefix("posts small blind ") {
                if let Some(amt) = parse_units(after_p.split_whitespace().next().unwrap_or("")) {
                    saw_blinds = true;
                    mark_active(&seat_no_to_idx, &mut seat_active, sno);
                    events.push(RawEvent::simple(sno, Street::Preflop, ActionKind::PostSb, amt));
                }
                continue;
            }
            if let Some(after_p) = act
                .strip_prefix("posts big blind ")
                .or_else(|| act.strip_prefix("posts post blind "))
            {
                if let Some(amt) = parse_units(after_p.split_whitespace().next().unwrap_or("")) {
                    saw_blinds = true;
                    mark_active(&seat_no_to_idx, &mut seat_active, sno);
                    events.push(RawEvent::simple(sno, Street::Preflop, ActionKind::PostBb, amt));
                }
                continue;
            }
            if let Some(after_p) = act.strip_prefix("posts ante ") {
                if let Some(amt) = parse_units(after_p.split_whitespace().next().unwrap_or("")) {
                    saw_ante_post = true;
                    mark_active(&seat_no_to_idx, &mut seat_active, sno);
                    events.push(RawEvent::simple(sno, Street::Preflop, ActionKind::PostAnte, amt));
                }
                continue;
            }
            if let Some(after_p) = act
                .strip_prefix("posts straddle ")
                .or_else(|| act.strip_prefix("posts live straddle "))
            {
                if let Some(amt) = parse_units(after_p.split_whitespace().next().unwrap_or("")) {
                    saw_blinds = true;
                    mark_active(&seat_no_to_idx, &mut seat_active, sno);
                    if amt > straddle_units {
                        straddle_units = amt;
                    }
                    events.push(RawEvent::simple(
                        sno,
                        Street::Preflop,
                        ActionKind::PostStraddle,
                        amt,
                    ));
                }
                continue;
            }
            if let Some(after_p) = act
                .strip_prefix("posts dead blind ")
                .or_else(|| act.strip_prefix("posts dead "))
            {
                if let Some(amt) = parse_units(after_p.split_whitespace().next().unwrap_or("")) {
                    mark_active(&seat_no_to_idx, &mut seat_active, sno);
                    if amt > bb_units && bb_units > 0 {
                        let dead = amt - bb_units;
                        events.push(RawEvent::simple(
                            sno,
                            Street::Preflop,
                            ActionKind::PostDead,
                            dead,
                        ));
                        events.push(RawEvent::simple(
                            sno,
                            Street::Preflop,
                            ActionKind::PostBb,
                            bb_units,
                        ));
                    } else {
                        events.push(RawEvent::simple(
                            sno,
                            Street::Preflop,
                            ActionKind::PostDead,
                            amt,
                        ));
                    }
                }
                continue;
            }

            // Voluntary decisions with per-second think time!
            let think_ms = compute_think_ms(prev_decision_ts_sec, last_line_ts_sec);
            let mut decision_emitted = false;

            if act.starts_with("fold") {
                let mut ev = RawEvent::simple(sno, current_street, ActionKind::Fold, 0);
                ev.time_ms = think_ms;
                events.push(ev);
                decision_emitted = true;
            } else if act.starts_with("check") {
                let mut ev = RawEvent::simple(sno, current_street, ActionKind::Check, 0);
                ev.time_ms = think_ms;
                events.push(ev);
                decision_emitted = true;
            } else if let Some(after_c) = act.strip_prefix("call ") {
                if let Some(amt) = parse_units(after_c.split_whitespace().next().unwrap_or("")) {
                    let mut ev = RawEvent::simple(sno, current_street, ActionKind::Call, amt);
                    ev.time_ms = think_ms;
                    events.push(ev);
                    decision_emitted = true;
                }
            } else if let Some(after_b) = act.strip_prefix("bets ").or_else(|| act.strip_prefix("bet ")) {
                if let Some(amt) = parse_units(after_b.split_whitespace().next().unwrap_or("")) {
                    let mut ev = RawEvent::simple(sno, current_street, ActionKind::Bet, amt);
                    ev.time_ms = think_ms;
                    events.push(ev);
                    decision_emitted = true;
                }
            } else if let Some(after_r) = act.strip_prefix("raise ").or_else(|| act.strip_prefix("raises ")) {
                // `Seat 3 raise 3.00 (Button Click) Total Bet:4.00`
                if let Some(total_bet) = extract_kv_units(act, "Total Bet:") {
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: current_street,
                        action: ActionKind::Raise,
                        amount: total_bet,
                        is_raise_to: true,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: think_ms,
                        synthesized: false,
                    });
                    decision_emitted = true;
                } else if let Some(amt) = parse_units(after_r.split_whitespace().next().unwrap_or("")) {
                    let mut ev = RawEvent::simple(sno, current_street, ActionKind::Raise, amt);
                    ev.time_ms = think_ms;
                    events.push(ev);
                    decision_emitted = true;
                }
            } else if let Some(after_ai) = act.strip_prefix("all-in ") {
                // `Seat 3 all-in 24.84 (Button Click) Total Bet:24.84` -> first number is exact chips added
                if let Some(amt) = parse_units(after_ai.split_whitespace().next().unwrap_or("")) {
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: current_street,
                        action: ActionKind::AllIn,
                        amount: amt,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: think_ms,
                        synthesized: false,
                    });
                    decision_emitted = true;
                }
            }

            if decision_emitted {
                if let Some(&sidx) = seat_no_to_idx.get(&sno) {
                    seat_active[sidx] = true;
                }
                if current_street == Street::Preflop {
                    saw_preflop_decision = true;
                }
                if let Some(sec) = last_line_ts_sec {
                    prev_decision_ts_sec = Some(sec);
                }
            }
        }
    }

    // Reconcile ClubGG GROSS collects -> NET collects BEFORE dropping inactive seats
    for ev in &events {
        if ev.action == ActionKind::Collect && ev.amount > 0 {
            if let Some(&sidx) = seat_no_to_idx.get(&ev.actor_seat) {
                seat_active[sidx] = true;
            }
        }
    }
    // PWC-3: ClubGG Backoffice exports emit `Dealt to Seat N [...]` for every dealt player;
    // only mark `is_hero` when strictly one seat received `Dealt to Seat`.
    if dealt_seat_indices.len() == 1 {
        seats[dealt_seat_indices[0]].is_hero = true;
    }
    let seats: Vec<RawSeat> = seats
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| seat_active[i] || (saw_group_ante && !seat_sitout[i]))
        .map(|(_, s)| s)
        .collect();
    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    if bb_units <= 0 {
        return Err(QuarantineReason::InvalidBigBlind);
    }
    if table_max == 0 {
        table_max = seats.len() as u8;
    }

    // Reconcile ClubGG GROSS collects -> NET collects BEFORE filtering out dropped seats
    // so `collect_entries.event_idx` stays valid!
    reconcile_clubgg_gross_collects(
        &mut events,
        &collect_entries,
        &subpot_fees,
        rake_units + jackpot_units,
    );
    events.retain(|e| e.actor_seat == 0xFF || seats.iter().any(|s| s.seat_no == e.actor_seat));

    let is_bomb_pot = saw_ante_post && !saw_blinds && !saw_preflop_decision && boards.lens[0] >= 3;

    Ok(RawParsedHand {
        room: Room::ClubGG,
        room_hand_id: hand_id,
        tournament_id: None,
        table_name,
        game_type,
        format: GameFormat::Cash,
        currency: Currency::Usd,
        table_max,
        button_seat,
        timestamp_utc,
        sb_units,
        bb_units,
        ante_units,
        straddle_units,
        buyin_cents: 0,
        bounty_pool_cents: 0,
        buyin_currency: pd_model::Currency::Chips,
        buyin_known: false,
        tournament_level: 0,
        rake_units,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units,
        cashout_fee_units: 0,
        total_pot_reported,
        is_rit,
        is_two_boards,
        is_bomb_pot,
        fixed_short_bb: false,
        seats,
        events,
        boards,
        raw_text: raw_hand.to_string(),
    })
}

fn parse_hms_line(line: &str) -> Option<u32> {
    let b = line.as_bytes();
    if b.len() != 8 || b[2] != b':' || b[5] != b':' {
        return None;
    }
    if !b[0].is_ascii_digit()
        || !b[1].is_ascii_digit()
        || !b[3].is_ascii_digit()
        || !b[4].is_ascii_digit()
        || !b[6].is_ascii_digit()
        || !b[7].is_ascii_digit()
    {
        return None;
    }
    let h = ((b[0] - b'0') * 10 + (b[1] - b'0')) as u32;
    let m = ((b[3] - b'0') * 10 + (b[4] - b'0')) as u32;
    let s = ((b[6] - b'0') * 10 + (b[7] - b'0')) as u32;
    if h < 24 && m < 60 && s < 60 {
        Some(h * 3600 + m * 60 + s)
    } else {
        None
    }
}

fn compute_think_ms(prev_sec: Option<u32>, cur_sec: Option<u32>) -> u32 {
    match (prev_sec, cur_sec) {
        (Some(p), Some(c)) => {
            let delta = if c >= p { c - p } else { (c + 86_400) - p };
            // Cap unrealistic rollover jumps > 10 minutes
            if delta <= 600 {
                delta * 1000
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn parse_clubgg_observer_line(line: &str, ts_sec: Option<u32>) -> Option<RawEvent> {
    let tms = ts_sec.unwrap_or(0).saturating_mul(1000);
    // `Table: PLO5: 40-150 (45%) Enter - Shniregus`
    if line.starts_with("Table:") && line.contains(" Enter - ") {
        return Some(RawEvent {
            actor_seat: 0xFF,
            street: Street::Meta,
            action: ActionKind::ObserverEnter,
            amount: 0,
            is_raise_to: false,
            is_allin_marked: false,
            board_idx: 0,
            time_ms: tms,
            synthesized: false,
        });
    }
    // `Seat 2 Shniregus SIT DOWN`
    if let Some(after) = line.strip_prefix("Seat ") {
        if line.ends_with(" SIT DOWN") {
            let sno = parse_leading_seat_no(after).map(|(n, _)| n).unwrap_or(0xFF);
            return Some(RawEvent {
                actor_seat: sno,
                street: Street::Meta,
                action: ActionKind::ObserverSitDown,
                amount: 0,
                is_raise_to: false,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: tms,
                synthesized: false,
            });
        }
        // `Seat 2 Shniregus BuyinChip:150.00 UserChip:150.00`
        if line.contains("BuyinChip:") {
            let amt = extract_kv_units(line, "BuyinChip:").unwrap_or(0);
            // Use 0xFF so `canonicalize_and_verify` preserves `amount` on Meta event cleanly
            return Some(RawEvent {
                actor_seat: 0xFF,
                street: Street::Meta,
                action: ActionKind::ObserverBuyin,
                amount: amt,
                is_raise_to: false,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: tms,
                synthesized: false,
            });
        }
    }
    None
}

fn emit_group_ante(seats: &[RawSeat], amt: Units, events: &mut Vec<RawEvent>) {
    for s in seats {
        events.push(RawEvent::simple(
            s.seat_no,
            Street::Preflop,
            ActionKind::PostAnte,
            amt,
        ));
    }
}

fn parse_leading_seat_no(after_seat: &str) -> Option<(u8, &str)> {
    let end = after_seat
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after_seat.len());
    if end == 0 {
        return None;
    }
    let sno = after_seat[..end].parse::<u8>().ok()?;
    Some((sno, &after_seat[end..]))
}

fn parse_clubgg_seat_line(line: &str) -> Option<RawSeat> {
    // `Seat 6 BB Princeza (101.00 in chips)` or `Seat 3 BB Bunyod1995 (154.14 in chips) Calltime (...)`
    let after = line.strip_prefix("Seat ")?;
    let (seat_no, rest) = parse_leading_seat_no(after)?;
    let rest = rest.trim_start();
    let in_chips_pos = rest.rfind(" in chips)")?;
    let open = rest[..in_chips_pos].rfind('(')?;
    let stack_str = rest[open + 1..in_chips_pos].trim();
    let starting_stack = parse_units(stack_str)?;
    let before_paren = rest[..open].trim();

    // Strip optional position tag (`SB`, `BB`, `BTN`, `CO`, `HJ`, `LJ`, `MP`, `UTG`, `UTG+1`, `EP`, `D`, `STR`)
    let player_name = strip_clubgg_pos_prefix(before_paren);
    let player_name = if player_name.is_empty() {
        format!("__EMPTY_SEAT_{seat_no}")
    } else {
        player_name.to_string()
    };

    Some(RawSeat {
        seat_no,
        player_name,
        starting_stack,
        bounty: 0,
        hole_cards: HoleCards::EMPTY,
        is_hero: false,
        is_sitting_out: false,
        showed_hand: false,
        mucked_hand: false,
    })
}

fn strip_clubgg_pos_prefix(s: &str) -> &str {
    let mut parts = s.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("");
    let Some(rest) = parts.next() else {
        return s;
    };
    let is_pos = matches!(
        first,
        "SB" | "BB"
            | "BTN"
            | "CO"
            | "HJ"
            | "LJ"
            | "MP"
            | "MP1"
            | "MP2"
            | "MP3"
            | "UTG"
            | "UTG1"
            | "UTG2"
            | "UTG+1"
            | "UTG+2"
            | "EP"
            | "EP1"
            | "EP2"
            | "D"
            | "STR"
    );
    if is_pos {
        rest.trim()
    } else {
        s
    }
}

fn parse_clubgg_board_street(
    line: &str,
    st: Street,
    street_prog: &mut StreetProgression,
    boards: &mut BoardSet,
    is_two_boards: &mut bool,
) -> Result<(), QuarantineReason> {
    // 2x BOARD: `*** FLOP *** #1 [TS TD AH] / #2 [5S 2D QD]`
    //           `*** TURN *** #1 [2S TC QD] [4C] / #2 [JH 5S TS] [4D]`
    if line.contains("#1 ") && line.contains("/ #2 ") {
        *is_two_boards = true;
        if let Some(p1) = line.find("#1 ") {
            if let Some(slash) = line[p1..].find("/ #2 ") {
                let seg1 = &line[p1 + 3..p1 + slash];
                let seg2 = &line[p1 + slash + 5..];
                let c1 = parse_cards_in_brackets(seg1);
                let c2 = parse_cards_in_brackets(seg2);
                street_prog.apply_street_board(0, st, &c1, boards)?;
                street_prog.apply_street_board(1, st, &c2, boards)?;
                return Ok(());
            }
        }
    }

    let cards = parse_cards_in_brackets(line);
    street_prog.apply_street_board(0, st, &cards, boards)
}

#[allow(clippy::too_many_arguments)]
fn parse_clubgg_summary_line(
    line: &str,
    seats: &mut [RawSeat],
    boards: &mut BoardSet,
    is_rit: &mut bool,
    is_two_boards: &mut bool,
    total_pot_reported: &mut Option<Units>,
    rake_units: &mut Units,
    jackpot_units: &mut Units,
    cur_board_idx: &mut u8,
    subpot_fees: &mut HashMap<(u8, u8), Units>,
    events: &mut Vec<RawEvent>,
    collect_entries: &mut Vec<RawCollectEntry>,
) {
    // `Total pot:306.50 Rake:5.00 Pot Count:2 Bad Beat Jackpot fee:0.25`
    if line.starts_with("Total pot:") {
        if let Some(v) = extract_kv_units(line, "Total pot:") {
            *total_pot_reported = Some(v);
        }
        if let Some(v) = extract_kv_units(line, "Rake:") {
            *rake_units = v;
        }
        if let Some(v) = extract_kv_units(line, "Bad Beat Jackpot fee:") {
            *jackpot_units = v;
        }
        return;
    }

    // Board section switchers: `#1/2 Board`, `#2/2 Board`, `RIT-1/2`, `RIT-2/2`, `RIT-3/3`
    if line.starts_with("#1/") {
        *is_two_boards = true;
        *cur_board_idx = 0;
        return;
    }
    if line.starts_with("#2/") {
        *is_two_boards = true;
        *cur_board_idx = 1;
        return;
    }
    if line.starts_with("RIT-1/") {
        *is_rit = true;
        *cur_board_idx = 0;
        return;
    }
    if line.starts_with("RIT-2/") {
        *is_rit = true;
        *cur_board_idx = 1;
        return;
    }
    if line.starts_with("RIT-3/") {
        *is_rit = true;
        *cur_board_idx = 2;
        return;
    }

    // Sub-pot rake/BBJ lines:
    // `#1 Board pot 73.16 | Rake 2.50 [Bad Beat Jackpot fee:0.25]`
    // `RIT-1 pot 41.53 | Rake 2.50 Bad Beat Jackpot fee:0.25`
    // `Pot Idx 0 - Pot:122.04 Rake:2.00 Bad Beat Jackpot fee:0.25`
    if line.starts_with("Pot Idx ") {
        let pidx = line[8..]
            .split_whitespace()
            .next()
            .and_then(|t| t.parse::<u8>().ok())
            .unwrap_or(0);
        let r = extract_kv_units(line, "Rake:")
            .or_else(|| extract_kv_units(line, "Rake "))
            .unwrap_or(0);
        let bbj = extract_kv_units(line, "Bad Beat Jackpot fee:").unwrap_or(0);
        *subpot_fees.entry((*cur_board_idx, pidx)).or_insert(0) += r + bbj;
        return;
    }
    if (line.starts_with("#1 Board pot ")
        || line.starts_with("#2 Board pot ")
        || line.starts_with("RIT-1 pot ")
        || line.starts_with("RIT-2 pot ")
        || line.starts_with("RIT-3 pot "))
        && line.contains("Rake")
    {
        let bidx = if line.starts_with("#2") || line.starts_with("RIT-2") {
            1
        } else if line.starts_with("RIT-3") {
            2
        } else {
            0
        };
        let r = extract_kv_units(line, "Rake:")
            .or_else(|| extract_kv_units(line, "Rake "))
            .unwrap_or(0);
        let bbj = extract_kv_units(line, "Bad Beat Jackpot fee:").unwrap_or(0);
        *subpot_fees.entry((bidx, 0)).or_insert(0) += r + bbj;
        return;
    }

    // `Board [Js Qd 5h 2h 3h]`
    if line.starts_with("Board [") {
        let cards = parse_cards_in_brackets(line);
        if !cards.is_empty() {
            let bidx = (*cur_board_idx as usize).min(2);
            if boards.lens[bidx] < cards.len() as u8 {
                boards.set_board(bidx, &cards);
            }
        }
        return;
    }

    // `Seat 2 Collects 184.46 from side pot - 1` / `Seat 3 collects 73.16 from #1 Board pot`
    if let Some(after_seat) = line.strip_prefix("Seat ") {
        if let Some((sno, rest)) = parse_leading_seat_no(after_seat) {
            let r = rest.trim();
            let after_col = r
                .strip_prefix("Collects ")
                .or_else(|| r.strip_prefix("collects "));
            if let Some(col_rest) = after_col {
                if let Some(amt) = parse_units(col_rest.split_whitespace().next().unwrap_or("")) {
                    let bidx = if col_rest.contains("#2 Board") || col_rest.contains("RIT-2") {
                        1
                    } else if col_rest.contains("RIT-3") {
                        2
                    } else if col_rest.contains("#1 Board") || col_rest.contains("RIT-1") {
                        0
                    } else {
                        *cur_board_idx
                    };
                    let pidx = if let Some(sp) = col_rest.find("side pot") {
                        col_rest[sp + 8..]
                            .split(|c: char| !c.is_ascii_digit())
                            .find(|t| !t.is_empty())
                            .and_then(|t| t.parse::<u8>().ok())
                            .unwrap_or(1)
                    } else {
                        0
                    };
                    let ev_idx = events.len();
                    let mut ev = RawEvent::simple(sno, Street::Showdown, ActionKind::Collect, amt);
                    ev.board_idx = bidx;
                    events.push(ev);
                    collect_entries.push(RawCollectEntry {
                        event_idx: ev_idx,
                        board_idx: bidx,
                        pot_idx: pidx,
                        gross_amount: amt,
                    });
                }
                return;
            }

            // Fill hole cards from summary seat lines if missing
            if r.contains('[') && r.starts_with(':') {
                if let Some(open) = r.find('[') {
                    if let Some(close) = r[open + 1..].find(']') {
                        let cards = parse_cards_in_brackets(&r[open..=open + 1 + close]);
                        if cards.len() >= 2 {
                            if let Some(seat) = seats.iter_mut().find(|s| s.seat_no == sno) {
                                if seat.hole_cards.is_empty() {
                                    seat.hole_cards = HoleCards::from_slice(&cards);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn reconcile_clubgg_gross_collects(
    events: &mut [RawEvent],
    collect_entries: &[RawCollectEntry],
    subpot_fees: &HashMap<(u8, u8), Units>,
    total_fees: Units,
) {
    if total_fees <= 0 || collect_entries.is_empty() {
        return;
    }

    let mut adjusted: Vec<(usize, Units)> = collect_entries
        .iter()
        .map(|c| (c.event_idx, c.gross_amount))
        .collect();

    let mut deducted: Units = 0;

    // First pass: deduct exact per-(board_idx, pot_idx) fees when reported individually
    if !subpot_fees.is_empty() {
        for (&(bidx, pidx), &fee) in subpot_fees {
            if fee <= 0 {
                continue;
            }
            let mut group: Vec<(usize, Units)> = collect_entries
                .iter()
                .enumerate()
                .filter(|(_, c)| c.board_idx == bidx && c.pot_idx == pidx)
                .map(|(gi, _)| (gi, adjusted[gi].1))
                .collect();
            if !group.is_empty() {
                let before_sum: Units = group.iter().map(|(_, a)| *a).sum();
                deduct_proportionally(&mut group, fee);
                let after_sum: Units = group.iter().map(|(_, a)| *a).sum();
                deducted += before_sum - after_sum;
                for (gi, new_amt) in group {
                    adjusted[gi].1 = new_amt;
                }
            }
        }
    }

    // Second pass: deduct any residual fees (e.g. single-pot hand with no sub-pot lines)
    let remaining = total_fees - deducted;
    if remaining > 0 {
        deduct_proportionally(&mut adjusted, remaining);
    }

    for (ev_idx, net_amt) in adjusted {
        events[ev_idx].amount = net_amt;
    }
}

fn extract_kv_units(line: &str, key: &str) -> Option<Units> {
    let pos = line.find(key)?;
    let after = line[pos + key.len()..].trim_start();
    let tok = after
        .split(|c: char| c.is_whitespace() || c == ',' || c == '|' || c == ')')
        .next()?;
    parse_units(tok)
}
