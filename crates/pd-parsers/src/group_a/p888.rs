//! 888poker hand history parser (Cash, MTT, BLAST/Spin, SNG, Snap, PLO4).
//!
//! Handles all documented 888 quirks:
//! - Cash (`$`, `€`, `£`), MTT, BLAST, SNG, Snap, PLO4 (`Pot Limit Omaha`, `*****  Hand History ...`);
//! - `raises [X]` prints incremental chips added (`is_raise_to = false`);
//! - `posts dead blind [$a + $b]` splits into `PostDead(a)` + `PostBb(b)`;
//! - short-BB all-in header corruption repair (`fix-888-raw.mjs` logic -> `fixed_short_bb = true`);
//! - automatic per-street `UncalledReturn` calculation (888 omits uncalled lines);
//! - exposed hole cards of ALL dealt players in `** Summary **` + `did not show his hand`;
//! - `sb_on_btn` / `bb_on_btn` preservation in Cash & accurate button reconstruction in MTT;
//! - exact Cash rake deduction (`net_pot - collected`) while keeping strict 0-rake verification in MTT.

use pd_model::{
    parse_units, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards, QuarantineReason,
    RawEvent, RawParsedHand, RawSeat, Room, Street, Units,
};

use crate::group_a::ps_common::{
    detect_currency, detect_game_type, extract_max_seats, merge_hole_cards, parse_dmy_hms_utc,
    parse_leading_units, StreetProgression,
};
use crate::group_b::common::slice_has_currency_marker;
use crate::tournament_meta::{detect_tournament_format_canonical, parse_tournament_buyin};
use crate::RoomParser;

pub struct P888Parser;

impl RoomParser for P888Parser {
    fn room(&self) -> Room {
        Room::Poker888
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let mut lines = raw_hand.lines().take(3);
        while let Some(l) = lines.next() {
            let t = l.trim_start_matches('\u{FEFF}').trim_start();
            if t.starts_with("#Game No")
                || t.starts_with("***** 888poker")
                || t.starts_with("***** Cassava")
                || t.starts_with("***** 888.com")
            {
                // Explicit 888 markers take precedence over the capitalization of "For".
                return true;
            }
            if t.starts_with("*****") && banner_game_id(t).is_some() {
                // Both Party and 888 use "** Dealing down cards **". Only 888 follows
                // its short banner with "<sb>/<bb> Blinds ... - *** <date>" (or dateless "- ***").
                if lines.next().is_some_and(|s| s.contains(" Blinds ") && s.contains(" - ***")) {
                    return true;
                }
                return !raw_hand.contains("Hand History For Game ")
                    && !raw_hand.contains("** Dealing down cards **")
                    && !raw_hand.contains("Tourney Texas")
                    && !raw_hand.contains("NL Texas");
            }
        }
        false
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        parse_888_hand(raw_hand)
    }
}

fn banner_game_id(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once("Hand History for Game ")
        .or_else(|| line.split_once("Hand History For Game "))?;
    rest.split_whitespace().next().filter(|id| !id.starts_with('*'))
}

fn parse_888_hand(raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
    let lines: Vec<&str> = raw_hand
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .collect();

    let mut room_hand_id = String::new();
    let mut tournament_id: Option<String> = None;
    let mut table_name = String::new();
    let mut game_type = GameType::Nlh;
    let mut is_cash = false;
    let mut is_tournament_line = false;
    let mut currency = Currency::Chips;
    let mut table_max: u8 = 0;
    let mut button_seat: u8 = 0;
    let mut timestamp_utc: i64 = 0;
    let mut sb_units: Units = 0;
    let mut bb_units: Units = 0;
    let mut ante_units: Units = 0;
    let mut buyin_cents: i32 = 0;
    let mut bounty_pool_cents: i32 = 0;
    let mut buyin_currency = Currency::Chips;
    let mut buyin_known = false;
    let mut title_for_format = String::new();

    let mut seats: Vec<RawSeat> = Vec::new();
    let mut events: Vec<RawEvent> = Vec::new();
    let mut boards = BoardSet::EMPTY;
    let mut street_prog = StreetProgression::default();

    let mut in_dealing = false;
    let mut in_summary = false;
    let mut current_street = Street::Preflop;

    // Track per-seat state for uncalled bet calculation, short-BB repair, and sitting-out pruning
    let mut rem_stacks: Vec<Units> = Vec::new();
    let mut street_bet: Vec<Units> = Vec::new();
    let mut ante_put: Vec<Units> = Vec::new();
    let mut total_put: Vec<Units> = Vec::new();
    let mut total_returned: Units = 0;
    let mut total_collected: Units = 0;
    let mut reported_pot = None;
    let mut reported_rake = None;
    let mut seat_active_in_hand: Vec<bool> = Vec::new();
    let mut seat_folded: Vec<bool> = Vec::new();
    let mut did_not_show: Vec<bool> = Vec::new();
    let mut summary_shows: Vec<(usize, HoleCards)> = Vec::new();
    let mut dealt_count: usize = 0;
    let mut last_dealt_idx: Option<usize> = None;

    // For short-BB & button repair
    let mut sb_post: Option<(usize, Units)> = None;
    let mut bb_post: Option<(usize, Units)> = None;
    let mut max_ante_posted: Units = 0;
    let mut header_seen_stakes = false;

    for raw_line in &lines {
        let line = raw_line.trim_start_matches('\u{FEFF}');
        if line.is_empty() {
            continue;
        }

        // 1. Hand ID lines
        if room_hand_id.is_empty() {
            if let Some(rest) = line.strip_prefix("#Game No") {
                if let Some(id_part) = rest.trim_start().strip_prefix(':') {
                    room_hand_id = id_part.trim().split_whitespace().next().unwrap_or("").to_owned();
                    continue;
                }
            }
        }
        if line.starts_with("*****") {
            if room_hand_id.is_empty() {
                if let Some(id) = banner_game_id(line) {
                    room_hand_id = id.to_owned();
                }
            }
            continue;
        }

        // 2. Summary section
        if in_summary {
            if let Some((idx, cards_part)) = parse_888_shows_line(line, &seats) {
                let hc = HoleCards::parse_tokens(cards_part);
                if !hc.is_empty() {
                    merge_hole_cards(&mut seats[idx].hole_cards, hc);
                    seat_active_in_hand[idx] = true;
                    summary_shows.push((idx, hc));
                }
                continue;
            }
            if let Some((idx, amount)) = parse_888_collected_line(line, &seats) {
                seat_active_in_hand[idx] = true;
                total_collected += amount;
                events.push(RawEvent::simple(
                    seats[idx].seat_no,
                    Street::Showdown,
                    ActionKind::Collect,
                    amount,
                ));
                continue;
            }
            if let Some(idx) = parse_888_noshow_line(line, &seats) {
                did_not_show[idx] = true;
                seat_active_in_hand[idx] = true;
                continue;
            }
            if let Some(idx) = parse_888_mucks_line(line, &seats) {
                seats[idx].mucked_hand = true;
                seat_active_in_hand[idx] = true;
                continue;
            }
            let line = line.trim();
            if line.starts_with("Total pot") || line.starts_with("Rake") || line.starts_with("No rake") {
                // A player can be named "Rake" / "RakeBack" / "Total pot"; skip non-fee seated-player lines.
                if let Some((idx, tail)) = split_888_actor(line, &seats) {
                    let name = seats[idx].player_name.as_str();
                    let is_fee_word = name == "Total pot" || name == "Rake" || name == "No rake";
                    let is_player_prose = tail.starts_with("did not collect")
                        || tail.starts_with("finished")
                        || tail.starts_with("doesn't")
                        || tail.starts_with("wins")
                        || tail.starts_with("sits")
                        || tail.starts_with("showed")
                        || tail.starts_with("mucked")
                        || tail.starts_with("collected");
                    if !is_fee_word || is_player_prose {
                        continue;
                    }
                }
                for field in line.split('|').map(str::trim) {
                    let (target, amount) = if let Some(rest) = summary_value(field, "Total pot") {
                        (&mut reported_pot, parse_leading_units(rest))
                    } else if let Some(rest) = summary_value(field, "Rake") {
                        (&mut reported_rake, parse_leading_units(rest))
                    } else if field == "No rake" {
                        (&mut reported_rake, Some(0))
                    } else {
                        continue;
                    };
                    let amount = amount
                        .ok_or_else(|| QuarantineReason::ParseError("888: invalid pot or rake".into()))?;
                    if target.replace(amount).is_some_and(|old| old != amount) {
                        return Err(QuarantineReason::ParseError("888: conflicting pot or rake".into()));
                    }
                }
            }
            continue;
        }

        // 3. Section markers (`** Dealing ... **`, `** Summary **`)
        if line.starts_with("** ") {
            if line.starts_with("** Dealing down cards") {
                street_prog.on_hole_cards()?;
                in_dealing = true;
                current_street = Street::Preflop;
            } else if line.starts_with("** Summary") {
                // Flush uncalled bet for the final betting street
                emit_uncalled_if_any(
                    current_street,
                    &seats,
                    &mut street_bet,
                    &mut rem_stacks,
                    &mut total_returned,
                    &mut events,
                );
                emit_uncalled_ante_if_allin(
                    &seats,
                    &street_bet,
                    &mut ante_put,
                    &mut rem_stacks,
                    &mut total_returned,
                    &mut events,
                );
                in_summary = true;
            } else if let Some((st, cards)) = parse_888_street_line(line) {
                // Flush uncalled bet on previous street before transitioning
                emit_uncalled_if_any(
                    current_street,
                    &seats,
                    &mut street_bet,
                    &mut rem_stacks,
                    &mut total_returned,
                    &mut events,
                );
                if st == Street::Flop {
                    emit_uncalled_ante_if_allin(
                        &seats,
                        &street_bet,
                        &mut ante_put,
                        &mut rem_stacks,
                        &mut total_returned,
                        &mut events,
                    );
                }
                street_bet.fill(0);
                street_prog.apply_street_board(0, st, &cards, &mut boards)?;
                current_street = st;
            }
            continue;
        }

        // 4. Header / seats / posts before `** Dealing down cards **`
        if !in_dealing {
            if !header_seen_stakes && line.contains(" Blinds ") {
                if let Some((sb, bb, gtype, cur, cash_flag, ts)) = parse_888_stakes_line(line) {
                    sb_units = sb;
                    bb_units = bb;
                    game_type = gtype;
                    currency = cur;
                    is_cash = cash_flag;
                    timestamp_utc = ts;
                    header_seen_stakes = true;
                    continue;
                }
            }
            if let Some(rest) = line.strip_prefix("Tournament #") {
                is_tournament_line = true;
                is_cash = false;
                currency = Currency::Chips;
                title_for_format = line.to_owned();
                let (tid, title) = crate::tournament_meta::split_tournament_header(rest);
                if !tid.is_empty() {
                    tournament_id = Some(tid.to_owned());
                }
                let pb = parse_tournament_buyin(title);
                buyin_cents = pb.buyin_cents;
                bounty_pool_cents = pb.bounty_pool_cents;
                buyin_currency = pb.currency;
                buyin_known = pb.known;
                if let Some(m) = extract_max_seats(line) {
                    table_max = m;
                }
                if let Some(tpos) = line.find("Table #") {
                    let after_t = &line[tpos + 7..];
                    let tnum = after_t.split_whitespace().next().unwrap_or("");
                    table_name = format!("Table #{tnum}");
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("Table ") {
                if !is_tournament_line {
                    is_cash = true;
                    if currency == Currency::Chips {
                        currency = Currency::Usd;
                    }
                }
                title_for_format = line.to_owned();
                if let Some(m) = extract_max_seats(line) {
                    table_max = m;
                }
                // Table name is up to "<N> Max" or "(Real Money)"
                let name_end = rest
                    .find(" Max")
                    .and_then(|p| rest[..p].rfind(' '))
                    .or_else(|| rest.find('('))
                    .unwrap_or(rest.len());
                table_name = rest[..name_end].trim().to_owned();
                continue;
            }
            if let Some(rest) = line.strip_prefix("Seat ") {
                if let Some(b_str) = rest.strip_suffix(" is the button") {
                    if let Ok(b) = b_str.trim().parse::<u8>() {
                        button_seat = b;
                        continue;
                    }
                }
                if let Some(seat) = parse_888_seat_line(line) {
                    rem_stacks.push(seat.starting_stack.max(0));
                    street_bet.push(0);
                    ante_put.push(0);
                    total_put.push(0);
                    seat_active_in_hand.push(false);
                    seat_folded.push(false);
                    did_not_show.push(false);
                    seats.push(seat);
                    continue;
                }
            }
            if line.starts_with("Total number of players") {
                continue;
            }
            // Post lines: "<name> posts (small blind|big blind|dead blind|ante) [...]"
            if let Some((idx, kind, a1, a2)) = parse_888_post_line(line, &seats) {
                seat_active_in_hand[idx] = true;
                let seat_no = seats[idx].seat_no;
                match kind {
                    Post888::Ante => {
                        let add = a1.min(rem_stacks[idx]);
                        rem_stacks[idx] -= add;
                        ante_put[idx] += add;
                        total_put[idx] += add;
                        max_ante_posted = max_ante_posted.max(add);
                        ante_units = ante_units.max(add);
                        if add > 0 {
                            let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostAnte, add);
                            ev.is_allin_marked = rem_stacks[idx] == 0;
                            events.push(ev);
                        }
                    }
                    Post888::Sb => {
                        let add = a1.min(rem_stacks[idx]);
                        rem_stacks[idx] -= add;
                        street_bet[idx] += add;
                        total_put[idx] += add;
                        if sb_post.is_none() {
                            sb_post = Some((idx, add));
                        }
                        if add > 0 {
                            let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostSb, add);
                            ev.is_allin_marked = rem_stacks[idx] == 0;
                            events.push(ev);
                        }
                    }
                    Post888::Bb => {
                        let add = a1.min(rem_stacks[idx]);
                        rem_stacks[idx] -= add;
                        street_bet[idx] += add;
                        total_put[idx] += add;
                        if bb_post.is_none() {
                            bb_post = Some((idx, add));
                        }
                        if add > 0 {
                            let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostBb, add);
                            ev.is_allin_marked = rem_stacks[idx] == 0;
                            events.push(ev);
                        }
                    }
                    Post888::Dead => {
                        // a1 = dead part (pot only), a2 = optional live part (counts as street bet)
                        if a1 > 0 {
                            let add_d = a1.min(rem_stacks[idx]);
                            rem_stacks[idx] -= add_d;
                            total_put[idx] += add_d;
                            if add_d > 0 {
                                let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostDead, add_d);
                                ev.is_allin_marked = rem_stacks[idx] == 0;
                                events.push(ev);
                            }
                        }
                        if a2 > 0 {
                            let add_l = a2.min(rem_stacks[idx]);
                            rem_stacks[idx] -= add_l;
                            street_bet[idx] += add_l;
                            total_put[idx] += add_l;
                            if add_l > 0 {
                                let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostBb, add_l);
                                ev.is_allin_marked = rem_stacks[idx] == 0;
                                events.push(ev);
                            }
                        }
                    }
                }
                continue;
            }
            continue;
        }

        // 5. Inside dealing/betting streets
        if let Some(rest) = line.strip_prefix("Dealt to ") {
            if let Some(bracket) = rest.rfind(" [") {
                let name = &rest[..bracket];
                let cards_part = &rest[bracket + 1..];
                if let Some(idx) = find_seat_exact(&seats, name) {
                    let hc = HoleCards::parse_tokens(cards_part);
                    if !hc.is_empty() {
                        merge_hole_cards(&mut seats[idx].hole_cards, hc);
                        seat_active_in_hand[idx] = true;
                        dealt_count += 1;
                        last_dealt_idx = Some(idx);
                    }
                }
            }
            continue;
        }

        if let Some((idx, action, amt, allin_marked)) =
            parse_888_action_line(line, &seats, &rem_stacks)
        {
            seat_active_in_hand[idx] = true;
            let seat_no = seats[idx].seat_no;
            match action {
                ActionKind::Fold => {
                    seat_folded[idx] = true;
                    events.push(RawEvent::simple(seat_no, current_street, ActionKind::Fold, 0));
                }
                ActionKind::Check => {
                    events.push(RawEvent::simple(seat_no, current_street, ActionKind::Check, 0));
                }
                ActionKind::Call | ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => {
                    if action == ActionKind::AllIn && amt <= 0 {
                        return Err(QuarantineReason::InvalidAction(format!(
                            "888: invalid all-in amount at seat {seat_no}"
                        )));
                    }
                    let add = amt.min(rem_stacks[idx]);
                    rem_stacks[idx] -= add;
                    street_bet[idx] += add;
                    total_put[idx] += add;
                    events.push(RawEvent {
                        actor_seat: seat_no,
                        street: current_street,
                        action,
                        amount: amt,
                        is_raise_to: false, // 888 ALWAYS prints incremental chips added!
                        is_allin_marked: allin_marked || rem_stacks[idx] == 0,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                _ => {}
            }
        }
    }

    if room_hand_id.is_empty() {
        return Err(QuarantineReason::ParseError("888: missing game id".into()));
    }
    // Recover missing blinds from actual posted SB/BB (888 server CSV-to-HH dumps write `/ Blinds ...`)
    if bb_units <= 0 {
        if let Some((_, bb_amt)) = bb_post {
            if bb_amt > 0 {
                bb_units = bb_amt;
            }
        }
        if sb_units <= 0 {
            if let Some((_, sb_amt)) = sb_post {
                if sb_amt > 0 {
                    sb_units = sb_amt;
                }
            }
        }
        if bb_units <= 0 && sb_units > 0 {
            bb_units = sb_units
                .checked_mul(2)
                .ok_or(QuarantineReason::InvalidBigBlind)?;
        }
    }
    // Detect 888 MTT server dumps where `Table  0 Max (Real Money)` has empty table name and tournament antes/chips
    if is_cash && !is_tournament_line && table_name.is_empty() && max_ante_posted > 0 && bb_units >= 50 * pd_model::UNIT_SCALE {
        is_cash = false;
        currency = Currency::Chips;
    }
    if !header_seen_stakes || bb_units <= 0 {
        return Err(QuarantineReason::InvalidBigBlind);
    }
    if !in_summary {
        // Incomplete/truncated hand without summary
        return Err(QuarantineReason::ParseError("888: missing summary".into()));
    }

    // Mark Hero only if a single player had `Dealt to` (not exposed export where every seat has `Dealt to`).
    if dealt_count == 1 {
        if let Some(idx) = last_dealt_idx {
            seats[idx].is_hero = true;
        }
    }

    // Detect Omaha variant from dealt card length if header said generic Omaha.
    let max_hole = seats.iter().map(|s| s.hole_cards.len).max().unwrap_or(0);
    if game_type == GameType::Plo4 {
        if max_hole == 5 {
            game_type = GameType::Plo5;
        } else if max_hole == 6 {
            game_type = GameType::Plo6;
        }
    }

    // Short-BB all-in header corruption repair (`fix-888-raw.mjs` logic)
    // AND HisHands / 888 MTT lagged-header blind repair:
    // - when a full-stack BB posts `bb_amt != bb_units`, trust the actual posted BB (e.g. header `30/60` while posts are `20/40`);
    // - when a full-stack SB posts `sb_amt < bb_units`, trust the actual posted SB (e.g. header `600/2500` while SB posted `1250`).
    let mut fixed_short_bb = false;
    if let Some((bb_idx, bb_amt)) = bb_post {
        let bb_stack = seats[bb_idx].starting_stack;
        let is_short_bb =
            bb_stack <= bb_amt.saturating_add(max_ante_posted) || bb_units < sb_units;
        if !is_short_bb && bb_amt > 0 && bb_amt != bb_units {
            bb_units = bb_amt;
        }
        if is_short_bb {
            if let Some((sb_idx, sb_amt)) = sb_post {
                let sb_stack = seats[sb_idx].starting_stack;
                let sb_short = sb_stack <= sb_amt.saturating_add(max_ante_posted);
                // Cash stakes: preserve real header when above the short post OR already >= 2*sb
                // (prevents `$0.10/$0.25` with an exact-BB all-in post `$0.25` from collapsing to `0.10/0.20`).
                let header_bb_is_stake = is_cash
                    && bb_units >= sb_units
                    && (bb_units > bb_amt || bb_units >= sb_units.saturating_mul(2));
                if !sb_short && sb_amt > 0 && !header_bb_is_stake {
                    let real_bb = sb_amt
                        .checked_mul(2)
                        .ok_or(QuarantineReason::InvalidBigBlind)?;
                    if real_bb != bb_units {
                        sb_units = sb_amt;
                        bb_units = real_bb;
                        fixed_short_bb = true;
                    }
                } else if bb_units < sb_units && sb_units > 0 {
                    bb_units = sb_units
                        .checked_mul(2)
                        .ok_or(QuarantineReason::InvalidBigBlind)?;
                    fixed_short_bb = true;
                }
            } else if bb_units < sb_units && sb_units > 0 {
                bb_units = sb_units
                    .checked_mul(2)
                    .ok_or(QuarantineReason::InvalidBigBlind)?;
                fixed_short_bb = true;
            }
        }
    }
    if let Some((sb_idx, sb_amt)) = sb_post {
        let sb_stack = seats[sb_idx].starting_stack;
        let sb_short = sb_stack <= sb_amt.saturating_add(max_ante_posted);
        if !sb_short && sb_amt > 0 && sb_amt < bb_units && sb_amt != sb_units {
            sb_units = sb_amt;
        }
    }

    // Format detection
    let format = if is_cash {
        if title_for_format.to_ascii_lowercase().contains("snap") {
            GameFormat::SnapZoom
        } else {
            GameFormat::Cash
        }
    } else {
        detect_tournament_format_canonical(
            Room::Poker888,
            &title_for_format,
            "",
            false,
            bounty_pool_cents,
        )
    };

    // Determine real showdown & emit `Show` events only for non-folded players who showed (and didn't have `did not show`).
    let non_folded_count = (0..seats.len())
        .filter(|&i| seat_active_in_hand[i] && !seat_folded[i])
        .count();
    let real_showdown = non_folded_count >= 2 && boards.lens[0] == 5;
    for (idx, _hc) in summary_shows {
        if !seat_folded[idx] && !did_not_show[idx] && real_showdown {
            seats[idx].showed_hand = true;
            events.push(RawEvent::simple(
                seats[idx].seat_no,
                Street::Showdown,
                ActionKind::Show,
                0,
            ));
        }
    }

    // Filter out inactive sitting-out seats (never posted, acted, showed, or collected)
    let mut active_seats: Vec<RawSeat> = Vec::with_capacity(seats.len());
    for (idx, s) in seats.into_iter().enumerate() {
        if seat_active_in_hand[idx] {
            active_seats.push(s);
        }
    }
    if active_seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    // Auto-detect datamined 888poker BLAST exports (3-max & 4-max hyper-turbo SNG exported with placeholder
    // `Tournament #123456789` header and starting pools of 900/1200/1500/2000/2400/6000 chips).
    let mut format = format;
    if format == GameFormat::Mtt && active_seats.len() <= 4 {
        let total_start_chips: i128 = active_seats
            .iter()
            .map(|s| s.starting_stack as i128)
            .sum();
        let u = pd_model::UNIT_SCALE as i128;
        let is_blast_pool = matches!(
            total_start_chips,
            x if x == 900 * u
                || x == 1200 * u
                || x == 1500 * u
                || x == 2000 * u
                || x == 2400 * u
                || x == 6000 * u
        );
        if is_blast_pool
            && (title_for_format.contains("Tournament #123456789")
                || (ante_units > 0 && bb_units <= 300 * pd_model::UNIT_SCALE))
        {
            format = GameFormat::BlastSpin;
        }
    }

    // Button repair:
    // - In Cash, keep `button_seat` if it matches an active seat so genuine `sb_on_btn` / `bb_on_btn` flags survive.
    // - In MTT/BLAST/SNG (where 888 exports placeholder buttons) OR when `button_seat` isn't seated, compute from SB/BB poster (`fix-888-raw.mjs`).
    let btn_is_seated = active_seats.iter().any(|s| s.seat_no == button_seat);
    if format.is_tournament() || !btn_is_seated {
        let mut sorted: Vec<u8> = active_seats.iter().map(|s| s.seat_no).collect();
        sorted.sort_unstable();
        let sb_seat_no = events
            .iter()
            .find(|e| e.action == ActionKind::PostSb)
            .map(|e| e.actor_seat);
        let bb_seat_no = events
            .iter()
            .find(|e| e.action == ActionKind::PostBb)
            .map(|e| e.actor_seat);
        let n = sorted.len();
        if n == 2 {
            if let Some(sb_no) = sb_seat_no {
                button_seat = sb_no;
            } else if let Some(bb_no) = bb_seat_no {
                if let Some(pos) = sorted.iter().position(|&x| x == bb_no) {
                    button_seat = sorted[(pos + 1) % 2];
                }
            }
        } else if n >= 3 {
            if let Some(sb_no) = sb_seat_no {
                if let Some(pos) = sorted.iter().position(|&x| x == sb_no) {
                    button_seat = sorted[(pos + n - 1) % n];
                }
            } else if let Some(bb_no) = bb_seat_no {
                if let Some(pos) = sorted.iter().position(|&x| x == bb_no) {
                    button_seat = sorted[(pos + n - 1) % n];
                }
            }
        }
    }

    if table_max == 0 {
        table_max = active_seats.len().max(6) as u8;
    }

    let sum_put_in: Units = total_put
        .iter()
        .copied()
        .try_fold(0i64, i64::checked_add)
        .ok_or_else(|| QuarantineReason::ParseError("888: pot overflow".into()))?;
    let net_pot = sum_put_in - total_returned;
    // 888 Cash omits rake (at most 10% or two cents on micro pots). Tournaments are rake-free.
    let valid_rake = |fee: Units| {
        fee == 0 || (!format.is_tournament()
            && fee > 0
            && ((fee as i128) * 10 <= net_pot as i128 || fee <= 200))
    };
    // 888 sometimes includes the full uncalled bet in the winner's award (e.g. a BB walk).
    // Subtracting only the excess over the pot would turn any rake into additional winnings.
    if total_returned > 0
        && total_collected > total_returned
        && total_collected <= sum_put_in
        // A small return can be less than rake. Require an explicit gross match then.
        && (total_collected > net_pot || reported_rake == Some(sum_put_in - total_collected))
        && valid_rake(sum_put_in - total_collected)
    {
        if let Some(owner) = events
            .iter()
            .find(|e| e.action == ActionKind::UncalledReturn && e.amount == total_returned)
            .map(|e| e.actor_seat)
        {
            let mut awards = events.iter_mut().filter(|e| e.action == ActionKind::Collect);
            if let (Some(award), None) = (awards.next(), awards.next()) {
                if award.actor_seat == owner {
                    award.amount -= total_returned;
                    total_collected -= total_returned;
                }
            }
        }
    }

    let rake_units = if net_pot > total_collected
        && total_collected > 0
        && valid_rake(net_pot - total_collected)
    {
        net_pot - total_collected
    } else {
        0
    };
    if reported_pot.is_some_and(|v| v != net_pot) || reported_rake.is_some_and(|v| v != rake_units) {
        return Err(QuarantineReason::ParseError("888: pot or rake mismatches summary".into()));
    }

    Ok(RawParsedHand {
        room: Room::Poker888,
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
        buyin_cents,
        bounty_pool_cents,
        buyin_currency,
        buyin_known,
        tournament_level: 0,
        rake_units,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(net_pot),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb,
        seats: active_seats,
        events,
        boards,
        raw_text: raw_hand.to_owned(),
    })
}

fn emit_uncalled_if_any(
    street: Street,
    seats: &[RawSeat],
    street_bet: &mut [Units],
    rem_stacks: &mut [Units],
    total_returned: &mut Units,
    events: &mut Vec<RawEvent>,
) {
    if !street.is_betting_street() || street_bet.is_empty() {
        return;
    }
    let mut max1: Units = 0;
    let mut max2: Units = 0;
    let mut leader: Option<usize> = None;
    for (i, &b) in street_bet.iter().enumerate() {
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
            rem_stacks[i] += excess;
            *total_returned += excess;
            street_bet[i] -= excess;
            events.push(RawEvent::simple(
                seats[i].seat_no,
                street,
                ActionKind::UncalledReturn,
                excess,
            ));
        }
    }
}

fn emit_uncalled_ante_if_allin(
    seats: &[RawSeat],
    street_bet: &[Units],
    ante_put: &mut [Units],
    rem_stacks: &mut [Units],
    total_returned: &mut Units,
    events: &mut Vec<RawEvent>,
) {
    if ante_put.is_empty() || !street_bet.iter().all(|&b| b == 0) {
        return;
    }
    let has_ante_allin = ante_put
        .iter()
        .enumerate()
        .any(|(i, &a)| a > 0 && rem_stacks[i] == 0);
    if !has_ante_allin {
        ante_put.fill(0);
        return;
    }
    let mut max1: Units = 0;
    let mut max2: Units = 0;
    let mut leader: Option<usize> = None;
    for (i, &a) in ante_put.iter().enumerate() {
        if a > max1 {
            max2 = max1;
            max1 = a;
            leader = Some(i);
        } else if a > max2 {
            max2 = a;
        }
    }
    let excess = max1 - max2;
    if excess > 0 {
        if let Some(i) = leader {
            rem_stacks[i] += excess;
            *total_returned += excess;
            events.push(RawEvent::simple(
                seats[i].seat_no,
                Street::Preflop,
                ActionKind::UncalledReturn,
                excess,
            ));
        }
    }
    ante_put.fill(0);
}

fn parse_888_stakes_line(line: &str) -> Option<(Units, Units, GameType, Currency, bool, i64)> {
    let blinds_pos = line.find(" Blinds ")?;
    let ratio = line[..blinds_pos].trim();
    let (sb_s, bb_s) = ratio.split_once('/')?;
    let sb = parse_units(sb_s).unwrap_or(0);
    let bb = parse_units(bb_s).unwrap_or(0);
    // Reject completely unparseable non-empty garbage while allowing blank `/ Blinds ...` server dumps
    if !sb_s.trim().is_empty() && sb == 0 && !sb_s.trim().starts_with('0') {
        return None;
    }
    if !bb_s.trim().is_empty() && bb == 0 && !bb_s.trim().starts_with('0') {
        return None;
    }
    let is_cash = slice_has_currency_marker(sb_s) || slice_has_currency_marker(bb_s);
    let currency = detect_currency(ratio, !is_cash);
    let rest = &line[blinds_pos + " Blinds ".len()..];
    let game_type = detect_game_type(rest);
    let ts = if let Some(star) = rest.find("***") {
        parse_dmy_hms_utc(rest[star + 3..].trim())
    } else {
        0
    };
    Some((sb, bb, game_type, currency, is_cash, ts))
}

fn parse_888_seat_line(line: &str) -> Option<RawSeat> {
    let rest = line.strip_prefix("Seat ")?;
    let colon = rest.find(": ")?;
    let seat_no: u8 = rest[..colon].trim().parse().ok()?;
    let after_colon = &rest[colon + 2..];
    // Match the rightmost `( <stack> )`
    let close_p = after_colon.rfind(')')?;
    let open_p = after_colon[..close_p].rfind('(')?;
    let name = after_colon[..open_p].trim_end();
    if name.is_empty() {
        return None;
    }
    let stack_str = after_colon[open_p + 1..close_p].trim();
    let starting_stack = parse_units(stack_str)?;
    Some(RawSeat {
        seat_no,
        player_name: name.to_owned(),
        starting_stack,
        bounty: 0,
        hole_cards: HoleCards::EMPTY,
        is_hero: false,
        is_sitting_out: false,
        showed_hand: false,
        mucked_hand: false,
    })
}

#[derive(Copy, Clone)]
enum Post888 {
    Ante,
    Sb,
    Bb,
    Dead,
}

fn parse_888_post_line(line: &str, seats: &[RawSeat]) -> Option<(usize, Post888, Units, Units)> {
    let (idx, tail) = split_888_actor(line, seats)?;
    let rest = tail.strip_prefix("posts ")?;
    let open = rest.find('[')?;
    let close = rest[open + 1..].find(']')?;
    let kind_str = rest[..open].trim();
    let inside = rest[open + 1..open + 1 + close].trim();

    match kind_str {
        "ante" => Some((idx, Post888::Ante, parse_units(inside)?, 0)),
        "small blind" => Some((idx, Post888::Sb, parse_units(inside)?, 0)),
        "big blind" => Some((idx, Post888::Bb, parse_units(inside)?, 0)),
        "dead blind" => {
            if let Some((a, b)) = inside.split_once('+') {
                Some((idx, Post888::Dead, parse_units(a.trim())?, parse_units(b.trim())?))
            } else {
                Some((idx, Post888::Dead, parse_units(inside)?, 0))
            }
        }
        _ => None,
    }
}

fn parse_888_action_line(
    line: &str,
    seats: &[RawSeat],
    rem_stacks: &[Units],
) -> Option<(usize, ActionKind, Units, bool)> {
    let (idx, tail) = split_888_actor(line, seats)?;
    let t = tail.trim();
    if t == "folds" || t.starts_with("folds ") {
        return Some((idx, ActionKind::Fold, 0, false));
    }
    if t == "checks" {
        return Some((idx, ActionKind::Check, 0, false));
    }
    if let Some(rest) = t.strip_prefix("calls") {
        let amt = parse_bracket_amount(rest)?;
        return Some((idx, ActionKind::Call, amt, false));
    }
    if let Some(rest) = t.strip_prefix("bets") {
        let amt = parse_bracket_amount(rest)?;
        return Some((idx, ActionKind::Bet, amt, false));
    }
    if let Some(rest) = t.strip_prefix("raises") {
        let amt = parse_bracket_amount(rest)?;
        return Some((idx, ActionKind::Raise, amt, false));
    }
    if let Some(rest) = t
        .strip_prefix("is all-In")
        .or_else(|| t.strip_prefix("is all-in"))
    {
        // Match canonical all-in accounting before computing uncalled bets and cash rake.
        let amt = match rest.trim() {
            "" | "." => rem_stacks[idx],
            _ => parse_bracket_amount(rest).unwrap_or(0),
        };
        return Some((idx, ActionKind::AllIn, amt, true));
    }
    None
}

fn parse_888_street_line(line: &str) -> Option<(Street, Vec<pd_model::Card>)> {
    let st = if line.starts_with("** Dealing flop **") {
        Street::Flop
    } else if line.starts_with("** Dealing turn **") {
        Street::Turn
    } else if line.starts_with("** Dealing river **") {
        Street::River
    } else {
        return None;
    };
    let open = line.find('[')?;
    let close = line[open + 1..].find(']')?;
    let inside = &line[open + 1..open + 1 + close];
    let cards: Vec<pd_model::Card> = inside
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .filter_map(pd_model::Card::parse)
        .collect();
    Some((st, cards))
}

fn parse_888_shows_line<'a>(line: &'a str, seats: &[RawSeat]) -> Option<(usize, &'a str)> {
    let (idx, tail) = split_888_actor(line, seats)?;
    let rest = tail.strip_prefix("shows ")?;
    if rest.starts_with('[') {
        Some((idx, rest))
    } else {
        None
    }
}

// Keep an empty value so a declared field without an amount fails validation.
fn summary_value<'a>(field: &'a str, label: &str) -> Option<&'a str> {
    field.strip_prefix(label).filter(|s| s.is_empty() || s.starts_with(char::is_whitespace))
}

fn parse_888_collected_line(line: &str, seats: &[RawSeat]) -> Option<(usize, Units)> {
    let (idx, tail) = split_888_actor(line, seats)?;
    let rest = tail.strip_prefix("collected ")?;
    let amt = parse_bracket_amount(rest)?;
    Some((idx, amt))
}

fn parse_888_noshow_line(line: &str, seats: &[RawSeat]) -> Option<usize> {
    let (idx, tail) = split_888_actor(line, seats)?;
    if tail.starts_with("did not show his hand") || tail.starts_with("did not show") {
        Some(idx)
    } else {
        None
    }
}

fn parse_888_mucks_line(line: &str, seats: &[RawSeat]) -> Option<usize> {
    let (idx, tail) = split_888_actor(line, seats)?;
    if tail.starts_with("mucks") {
        Some(idx)
    } else {
        None
    }
}

fn parse_bracket_amount(s: &str) -> Option<Units> {
    let open = s.find('[')?;
    let close = s[open + 1..].find(']')?;
    parse_units(s[open + 1..open + 1 + close].trim())
}

fn split_888_actor<'a>(line: &'a str, seats: &[RawSeat]) -> Option<(usize, &'a str)> {
    let mut best: Option<(usize, usize)> = None;
    for (idx, s) in seats.iter().enumerate() {
        let name = s.player_name.as_str();
        if let Some(rest) = line.strip_prefix(name) {
            if rest.starts_with(char::is_whitespace) {
                if best.is_none_or(|(_, blen)| name.len() > blen) {
                    best = Some((idx, name.len()));
                }
            }
        }
    }
    best.map(|(idx, len)| (idx, line[len..].trim_start()))
}

fn find_seat_exact(seats: &[RawSeat], name: &str) -> Option<usize> {
    seats
        .iter()
        .position(|s| s.player_name == name)
        .or_else(|| {
            let t = name.trim();
            seats.iter().position(|s| s.player_name.trim() == t)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RoomParser;

    #[test]
    fn dateless_plo_short_banner_and_player_named_rake_parse_cleanly() {
        let dateless_plo = "\
*****  Hand History for Game 821390644 *****
$0.50/$1 Blinds Pot Limit Omaha - ***
Table Alpha 6 Max (Real Money)
Seat 1 is the button
Total number of players : 2
Seat 1: Rake ($100)
Seat 2: Villain ($100)
Rake posts small blind [$0.50]
Villain posts big blind [$1]
** Dealing down cards **
Rake raises [$2]
Villain folds
** Summary **
Rake finished the tournament in 3rd place
Rake collected [$2]
";
        let p = P888Parser;
        assert!(p.can_parse(dateless_plo));
        let parsed = p.parse_hand(dateless_plo).expect("should parse dateless 888 PLO4 + Rake player");
        assert_eq!(parsed.game_type, GameType::Plo4);
    }
}
