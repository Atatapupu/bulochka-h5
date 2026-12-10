//! CoinPoker hand history parser (2026 native Cash / BombPot / MTT + H2N4 `9900` + H2N3 `CPR_`).
//!
//! Handles all real-world CoinPoker formats & edge cases:
//! - Currency `₮` (USDT) and thousands commas (`1,131.50`);
//! - Timezone offsets `+03`, `MSK`, `GMT`, `UTC`, etc. -> exact UTC epoch seconds;
//! - Native keywords: `STRADDLE`, `ALLIN`, `RETURN` (`UncalledReturn`), `posts auto big blind`;
//! - `Splash Fee`, `SPLASH dropped` / `MEGA SPLASH dropped` (recorded as `ActionKind::SplashDrop`
//!   while keeping exact net parity when CoinPoker pays splash outside `collected`);
//! - `cashed out` (both loser insurance cashout paid by room & winner cashout delta);
//! - Multi-run RIT (`FIRST`/`SECOND`/`THIRD` `FLOP`/`TURN`/`RIVER`/`SHOWDOWN`) with proper
//!   street-bet reset and full 5-card board population for all boards;
//! - `NLH BombPot` / `PLO BombPot` (two simultaneous boards bet across flop/turn/river);
//! - Per-player ante properly subtracted from net;
//! - H2N4 `9900`-prefixed IDs (dedup-normalized by `pd_model::compute_hand_dedup_key`),
//!   `posts ante 0`, repeated folds, and `*** SHOW DOWN ***` (with space).

use pd_model::{
    parse_units, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards, QuarantineReason,
    RawEvent, RawParsedHand, RawSeat, Room, Street, Units,
};

use crate::group_a::ps_common::{
    contains_ascii_ci, detect_currency, detect_game_type, extract_button_seat,
    extract_header_timestamp, extract_max_seats, extract_table_name_fast, find_seat_by_name,
    merge_hole_cards, parse_bracket_cards, parse_leading_units, parse_level, parse_ps_seat_line,
    parse_ps_table_line, parse_stakes_parens, parse_summary_pot_line, split_actor_colon,
    split_actor_space, StreetProgression,
};
use crate::tournament_meta::{detect_tournament_format_canonical, parse_tournament_buyin};
use crate::RoomParser;

pub struct CoinPokerParser;

impl RoomParser for CoinPokerParser {
    fn room(&self) -> Room {
        Room::CoinPoker
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let first = raw_hand
            .lines()
            .next()
            .unwrap_or("")
            .trim_start_matches('\u{FEFF}');
        if first.starts_with("CoinPoker Hand #") {
            return true;
        }
        if let Some(after_h) = first.strip_prefix("Hand #") {
            let after_digits = after_h.trim_start_matches(|c: char| c.is_ascii_digit());
            if after_digits.len() < after_h.len() && after_digits.starts_with(": ") {
                let mut iter = raw_hand
                    .lines()
                    .skip(1)
                    .map(str::trim)
                    .filter(|l| !l.is_empty());
                if iter.next().is_some_and(|l2| l2.starts_with("Tournament '"))
                    || ((after_digits.contains(": NLH ") || after_digits.contains(": PLO"))
                        && after_digits.contains('(')
                        && (raw_hand.contains('₮')
                            || raw_hand.contains("ALLIN ")
                            || raw_hand.contains("RETURN ")
                            || raw_hand.contains("Tournament '")))
                {
                    return true;
                }
            }
        }
        if first.starts_with("PokerStars Hand #") {
            if first.contains('₮') {
                return true;
            }
            if let Some(t) = extract_table_name_fast(raw_hand) {
                return t.starts_with("CPR_")
                    || is_converted_coinpoker_tournament(raw_hand, first, t);
            }
        }
        false
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        parse_coinpoker_hand(raw_hand)
    }
}

fn is_converted_coinpoker_tournament(raw_hand: &str, first: &str, table_name: &str) -> bool {
    let Some(after_tournament) = first.split_once("Tournament #").map(|(_, rest)| rest) else {
        return false;
    };
    let tournament_id = after_tournament
        .split(|c: char| c == ',' || c.is_whitespace())
        .next()
        .unwrap_or("");
    if tournament_id.is_empty()
        || !tournament_id.bytes().all(|b| b.is_ascii_digit())
        || table_name != tournament_id
    {
        return false;
    }

    let mut has_hex_seat = false;
    let mut has_gg_marker = false;
    for line in raw_hand.lines() {
        if line.starts_with("*** HOLE CARDS ***") {
            break;
        }
        if !has_hex_seat {
            if let Some(rest) = line.strip_prefix("Seat ") {
                if let Some((_, after_seat)) = rest.split_once(": ") {
                    let name = after_seat.split(" (").next().unwrap_or("");
                    has_hex_seat = name.len() == 8 && name.bytes().all(|b| b.is_ascii_hexdigit());
                }
            }
        }
        if !has_gg_marker {
            has_gg_marker = line.match_indices("_GG").any(|(pos, _)| {
                line[pos + 3..]
                    .chars()
                    .next()
                    .is_none_or(|c| matches!(c, ' ' | ':' | '\r'))
            });
        }
        if has_hex_seat && has_gg_marker {
            break;
        }
    }

    let summary = raw_hand.rfind("*** SUMMARY ***").map(|pos| &raw_hand[pos..]);
    let has_gg_footer = summary.is_some_and(|tail| {
        tail.contains("| Jackpot ")
            && tail.contains("| Bingo ")
            && tail.contains("| Fortune ")
            && tail.contains("| Tax ")
    });
    let has_complete_summary = summary.is_some_and(|tail| {
        tail.contains("Total pot ") && tail.contains("| Rake ")
    });
    (has_hex_seat && has_gg_footer && has_complete_summary) || !has_gg_marker
}

struct HeaderInfo {
    room_hand_id: String,
    tournament_id: Option<String>,
    game_type: GameType,
    is_tournament: bool,
    is_bomb_pot: bool,
    currency: Currency,
    sb_units: Units,
    bb_units: Units,
    ante_units: Units,
    buyin_cents: i32,
    bounty_pool_cents: i32,
    buyin_currency: Currency,
    buyin_known: bool,
    tournament_level: i16,
    timestamp_utc: i64,
    title: String,
}

fn parse_header(line: &str) -> Result<HeaderInfo, QuarantineReason> {
    let clean = line.trim_start_matches('\u{FEFF}').trim();
    let hash_pos = clean
        .find("Hand #")
        .ok_or_else(|| QuarantineReason::ParseError("coinpoker: missing Hand #".into()))?;
    let after_hash = &clean[hash_pos + "Hand #".len()..];
    let colon_pos = after_hash
        .find(':')
        .ok_or_else(|| QuarantineReason::ParseError("coinpoker: missing colon after id".into()))?;
    let room_hand_id = after_hash[..colon_pos].trim().to_owned();
    let rest = after_hash[colon_pos + 1..].trim();

    let is_bomb_pot = contains_ascii_ci(rest, b"bombpot") || contains_ascii_ci(rest, b"bomb pot");
    let game_type = detect_game_type(rest);
    let timestamp_utc = extract_header_timestamp(rest);

    let mut tournament_id = None;
    let mut is_tournament = false;
    let mut buyin_cents = 0;
    let mut bounty_pool_cents = 0;
    let mut buyin_currency = Currency::Chips;
    let mut buyin_known = false;
    let mut tournament_level = 0;
    let mut title = rest.to_owned();

    if let Some(tpos) = rest.find("Tournament #") {
        is_tournament = true;
        let after_t = &rest[tpos + "Tournament #".len()..];
        let tid_end = after_t
            .find(|c: char| c == ',' || c.is_whitespace())
            .unwrap_or(after_t.len());
        tournament_id = Some(after_t[..tid_end].to_owned());
        let pb = parse_tournament_buyin(after_t);
        buyin_cents = pb.buyin_cents;
        bounty_pool_cents = pb.bounty_pool_cents;
        buyin_currency = pb.currency;
        buyin_known = pb.known;
        title = after_t.to_owned();
    }

    if let Some(lpos) = rest.find("Level") {
        let after_l = rest[lpos + 5..].trim_start();
        let lvl_tok = after_l
            .split(|c: char| c.is_whitespace() || c == '(')
            .next()
            .unwrap_or("");
        tournament_level = parse_level(lvl_tok);
    }

    // Find stakes parentheses `(...)` containing `/`
    let (sb_units, bb_units, ante_units, stakes_slice) = find_stakes_in_header(rest)
        .ok_or_else(|| QuarantineReason::ParseError(format!("coinpoker: cannot parse stakes in `{clean}`")))?;

    let currency = if is_tournament {
        Currency::Chips
    } else if stakes_slice.contains('₮') || rest.contains("CPCC") || rest.contains('₮') {
        Currency::Usdt
    } else {
        detect_currency(stakes_slice, false)
    };

    Ok(HeaderInfo {
        room_hand_id,
        tournament_id,
        game_type,
        is_tournament,
        is_bomb_pot,
        currency,
        sb_units,
        bb_units,
        ante_units,
        buyin_cents,
        bounty_pool_cents,
        buyin_currency,
        buyin_known,
        tournament_level,
        timestamp_utc,
        title,
    })
}

fn find_stakes_in_header(rest: &str) -> Option<(Units, Units, Units, &str)> {
    let mut scan = rest;
    while let Some(open) = scan.find('(') {
        let after_open = &scan[open + 1..];
        // Handle optional nested parens (e.g. `(100/200(25))`)
        let mut depth = 1usize;
        let mut end = None;
        for (i, ch) in after_open.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let close = end?;
        let inside = &after_open[..close];
        if inside.contains('/') {
            if let Some((sb, bb, ante)) = parse_stakes_parens(inside) {
                return Some((sb, bb, ante, inside));
            }
        }
        scan = &after_open[close + 1..];
    }
    None
}

fn parse_coinpoker_hand(raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
    let lines: Vec<&str> = raw_hand.lines().map(|l| l.trim_end_matches('\r')).collect();
    if lines.len() < 3 {
        return Err(QuarantineReason::ParseError("coinpoker: too few lines".into()));
    }

    let mut hdr = parse_header(lines[0])?;
    let mut table_name = String::new();
    let mut table_max: u8 = 6;
    let mut button_seat: u8 = 0;

    // Parse line 2: either `Table '...' N-max Seat #B is the button` OR `Tournament 'name' 'tid' N-max Seat #B is the button`
    let line1 = lines[1].trim();
    if let Some((tn, tmax, btn)) = parse_ps_table_line(line1) {
        table_name = tn;
        table_max = tmax;
        button_seat = btn;
    } else if let Some(rest) = line1.strip_prefix("Tournament '") {
        hdr.is_tournament = true;
        hdr.currency = Currency::Chips;
        // Format: Tournament '<name>' '<tid>' <N>-max Seat #<btn> is the button
        if let Some(end1) = rest.find("' '") {
            let tname = &rest[..end1];
            let after1 = &rest[end1 + 3..];
            if let Some(end2) = after1.find('\'') {
                let tid = &after1[..end2];
                let after2 = &after1[end2 + 1..];
                hdr.tournament_id = Some(tid.to_owned());
                hdr.title = tname.to_owned();
                let pb = parse_tournament_buyin(tname);
                if pb.known {
                    hdr.buyin_cents = pb.buyin_cents;
                    hdr.bounty_pool_cents = pb.bounty_pool_cents;
                    hdr.buyin_currency = pb.currency;
                    hdr.buyin_known = true;
                }
                table_name = tname.to_owned();
                table_max = extract_max_seats(after2).unwrap_or(8);
                button_seat = extract_button_seat(after2).unwrap_or(0);
            }
        }
    }

    // Parse seats (lines starting with `Seat ` before posts / `*** HOLE CARDS ***`)
    let mut seats: Vec<RawSeat> = Vec::new();
    let mut idx = 2usize;
    while idx < lines.len() {
        let l = lines[idx];
        if l.starts_with("Seat ") {
            if let Some(s) = parse_ps_seat_line(l) {
                seats.push(s);
                idx += 1;
                continue;
            }
        }
        break;
    }
    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }
    if seats.len() > 16 {
        return Err(QuarantineReason::ParseError("coinpoker: too many seats (>16)".into()));
    }

    let n = seats.len();
    let orig_sitting_out: Vec<bool> = seats.iter().map(|s| s.is_sitting_out).collect();
    let mut seat_active = [false; 16];
    let mut seat_folded = [false; 16];
    let mut posted_sb_ev: [Option<(usize, Units)>; 16] = [None; 16];
    let mut posted_bb_seat = [false; 16];
    let mut seen_hole_cards = false;
    let mut rem_stacks: [Units; 16] = [0; 16];
    for (i, s) in seats.iter().enumerate() {
        rem_stacks[i] = s.starting_stack.max(0);
    }
    let mut street_put: [Units; 16] = [0; 16];
    let mut total_put: [Units; 16] = [0; 16];
    let mut total_returned: Units = 0;
    let mut total_collected: Units = 0;
    let mut summary_collects: Vec<(usize, Units)> = Vec::new();
    let mut had_allin = false;

    let mut events: Vec<RawEvent> = Vec::new();
    let mut boards = BoardSet::EMPTY;
    let mut street_prog = StreetProgression::default();
    let mut current_street = Street::Preflop;
    let mut showdown_board_idx: u8 = 0;
    let mut in_summary = false;

    let mut straddle_units: Units = 0;
    let mut rake_units: Units = 0;
    let mut splash_fee_units: Units = 0;
    let mut splash_dropped_seen: Units = 0;
    let mut jackpot_units: Units = 0;
    let mut total_pot_reported: Option<Units> = None;
    let mut is_rit = false;
    let mut is_two_boards = hdr.is_bomb_pot;
    let mut seen_show_on_board: Vec<(usize, u8)> = Vec::new();
    let mut cashouts: Vec<(usize, Units, Units)> = Vec::new(); // (seat_idx, payout, fee)
    let mut second_flop_seen = false;
    let mut actions_after_second_flop = false;

    let mut dealt_with_cards_count = 0usize;
    let mut last_dealt_idx: Option<usize> = None;

    for &raw_l in &lines[idx..] {
        let l = raw_l.trim_end();
        if l.is_empty() {
            continue;
        }

        if l == "*** SUMMARY ***" {
            in_summary = true;
            continue;
        }

        if in_summary {
            if l.starts_with("Total pot ") {
                let (tp, rk, sf, jp) = parse_summary_pot_line(l);
                total_pot_reported = tp;
                rake_units = rk;
                splash_fee_units = sf;
                jackpot_units = jp;
                continue;
            }
            if l.starts_with("Hand was run ") {
                if l.contains("two times") || l.contains("twice") || l.contains("three times") {
                    is_rit = true;
                }
                continue;
            }
            if let Some((bidx, cards)) = parse_summary_board_line(l) {
                if !cards.is_empty() && boards.lens[bidx] < cards.len() as u8 {
                    boards.set_board(bidx, &cards);
                }
                if bidx >= 1 && !cards.is_empty() {
                    is_rit = true;
                }
                continue;
            }
            // Populate hole cards & optional summary collects from `*** SUMMARY ***`
            if l.starts_with("Seat ") {
                if let Some((sidx, hc, showed, mucked)) = parse_summary_seat_cards(l, &seats) {
                    if !hc.is_empty() {
                        merge_hole_cards(&mut seats[sidx].hole_cards, hc);
                    }
                    if showed {
                        seats[sidx].showed_hand = true;
                    }
                    if mucked {
                        seats[sidx].mucked_hand = true;
                    }
                }
                if let Some((sidx, amt)) = parse_summary_seat_won(l, &seats) {
                    summary_collects.push((sidx, amt));
                }
            }
            continue;
        }

        // Street / section markers
        if l.starts_with("*** ") {
            if l == "*** HOLE CARDS ***" {
                street_prog.on_hole_cards()?;
                current_street = Street::Preflop;
                seen_hole_cards = true;
                continue;
            }
            if let Some(bidx) = parse_showdown_marker(l) {
                street_prog.on_showdown(bidx as usize)?;
                current_street = Street::Showdown;
                showdown_board_idx = bidx;
                if bidx >= 1 {
                    is_rit = true;
                }
                continue;
            }
            if let Some((bidx, st, cards)) = parse_street_marker(l) {
                if bidx >= 1 {
                    is_rit = true;
                    if st == Street::Flop {
                        second_flop_seen = true;
                    }
                }
                // Each street line carries full board prefix + new card(s), e.g. `[Qs 4s 8c] [Qh]`
                street_prog.apply_street_board(bidx, st, &cards, &mut boards)?;
                // Advance street forward (in normal RIT, SECOND FLOP/TURN/RIVER happens after FIRST RIVER
                // with no further betting; in Bomb Pot, FIRST+SECOND FLOP happen together on Street::Flop).
                if bidx == 0 && st != current_street {
                    current_street = st;
                    street_put.fill(0);
                }
                continue;
            }
            continue;
        }

        // Splash drop line (e.g., `MEGA SPLASH dropped ₮40` or `SPLASH dropped ₮20`)
        if let Some(pos) = l.find("SPLASH dropped ") {
            let after = &l[pos + "SPLASH dropped ".len()..];
            if let Some(drop_u) = parse_leading_units(after) {
                if drop_u > 0 {
                    splash_dropped_seen += drop_u;
                    events.push(RawEvent::simple(
                        0xFF,
                        Street::Preflop,
                        ActionKind::SplashDrop,
                        drop_u,
                    ));
                }
            }
            continue;
        }

        // `Dealt to <name> [c1 c2 ...]` (CoinPoker prints `Dealt to <villain>` without cards too)
        if let Some(rest) = l.strip_prefix("Dealt to ") {
            if let Some(bpos) = rest.rfind(" [") {
                let name = &rest[..bpos];
                let cards_part = &rest[bpos + 1..];
                if let Some(sidx) = find_seat_by_name(&seats, name) {
                    let hc = HoleCards::parse_tokens(cards_part);
                    if !hc.is_empty() {
                        merge_hole_cards(&mut seats[sidx].hole_cards, hc);
                        dealt_with_cards_count += 1;
                        last_dealt_idx = Some(sidx);
                        seat_active[sidx] = true;
                    }
                }
            } else if let Some(sidx) = find_seat_by_name(&seats, rest.trim_end()) {
                seat_active[sidx] = true;
            }
            continue;
        }

        // `Uncalled bet (X) returned to <name>` (H2N4 / H2N3 style)
        if let Some(rest) = l.strip_prefix("Uncalled bet (") {
            if let Some(close) = rest.find(") returned to ") {
                let amt_str = &rest[..close];
                let who = &rest[close + ") returned to ".len()..];
                if let (Some(amt), Some(sidx)) =
                    (parse_units(amt_str), find_seat_by_name(&seats, who))
                {
                    seat_active[sidx] = true;
                    rem_stacks[sidx] += amt;
                    street_put[sidx] = (street_put[sidx] - amt).max(0);
                    total_returned += amt;
                    events.push(RawEvent::simple(
                        seats[sidx].seat_no,
                        current_street,
                        ActionKind::UncalledReturn,
                        amt,
                    ));
                }
            }
            continue;
        }

        // `<name>: <action>`
        if let Some((sidx, act)) = split_actor_colon(l, &seats) {
            let seat_no = seats[sidx].seat_no;
            let act_trim = act.trim();

            if act_trim == "folds" || act_trim.starts_with("folds ") {
                if let Some(rest) = act_trim.strip_prefix("folds ") {
                    let hc = HoleCards::parse_bracketed(rest);
                    if !hc.is_empty() {
                        merge_hole_cards(&mut seats[sidx].hole_cards, hc);
                    }
                }
                // Ignore repeated folds (H2N4 CoinPoker quirk)
                if !seat_folded[sidx] {
                    seat_folded[sidx] = true;
                    seat_active[sidx] = true;
                    if second_flop_seen && current_street == Street::Flop {
                        actions_after_second_flop = true;
                    }
                    events.push(RawEvent::simple(seat_no, current_street, ActionKind::Fold, 0));
                }
                continue;
            }
            if act_trim == "checks" {
                seat_active[sidx] = true;
                if second_flop_seen && current_street == Street::Flop {
                    actions_after_second_flop = true;
                }
                events.push(RawEvent::simple(seat_no, current_street, ActionKind::Check, 0));
                continue;
            }
            if let Some(rest) = act_trim
                .strip_prefix("posts ante ")
                .or_else(|| act_trim.strip_prefix("posts the ante "))
            {
                let amt = parse_leading_units(rest).unwrap_or(0);
                seat_active[sidx] = true;
                // Skip zero-amount ante (`posts ante 0` in H2N4 CoinPoker)
                if amt > 0 {
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    total_put[sidx] += add;
                    hdr.ante_units = hdr.ante_units.max(amt);
                    let ai = rest.contains("ALLIN") || rest.contains("all-in") || rem_stacks[sidx] == 0;
                    if ai {
                        had_allin = true;
                    }
                    events.push(RawEvent {
                        actor_seat: seat_no,
                        street: Street::Preflop,
                        action: ActionKind::PostAnte,
                        amount: amt,
                        is_raise_to: false,
                        is_allin_marked: ai,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("posts small blind ") {
                if seen_hole_cards && posted_sb_ev[sidx].is_some() {
                    continue;
                }
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    let ai = rest.contains("ALLIN") || rest.contains("all-in") || rem_stacks[sidx] == 0;
                    if ai {
                        had_allin = true;
                    }
                    let ev_idx = events.len();
                    posted_sb_ev[sidx] = Some((ev_idx, add));
                    events.push(RawEvent {
                        actor_seat: seat_no,
                        street: Street::Preflop,
                        action: ActionKind::PostSb,
                        amount: amt,
                        is_raise_to: false,
                        is_allin_marked: ai,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                continue;
            }
            if let Some(rest) = act_trim
                .strip_prefix("posts big blind ")
                .or_else(|| act_trim.strip_prefix("posts auto big blind "))
            {
                if seen_hole_cards && posted_bb_seat[sidx] {
                    continue;
                }
                let is_auto_bb = act_trim.starts_with("posts auto big blind ");
                if let Some(mut amt) = parse_leading_units(rest) {
                    // March 2026 CoinPoker client bug: `posts auto big blind` logs `ante_units` (e.g. ₮0.32)
                    // instead of `bb_units` (e.g. ₮2) even though the player actually posted a full BB and can check preflop.
                    if is_auto_bb
                        && amt < hdr.bb_units
                        && hdr.ante_units > 0
                        && amt == hdr.ante_units
                        && rem_stacks[sidx] >= hdr.bb_units
                    {
                        amt = hdr.bb_units;
                    }
                    seat_active[sidx] = true;
                    if let Some((sb_ev_idx, sb_add)) = posted_sb_ev[sidx].take() {
                        if let Some(prev_ev) = events.get_mut(sb_ev_idx) {
                            if prev_ev.action == ActionKind::PostSb {
                                prev_ev.action = ActionKind::PostDead;
                                street_put[sidx] = (street_put[sidx] - sb_add).max(0);
                            }
                        }
                    }
                    posted_bb_seat[sidx] = true;
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    let ai = rest.contains("ALLIN") || rest.contains("all-in") || rem_stacks[sidx] == 0;
                    if ai {
                        had_allin = true;
                    }
                    events.push(RawEvent {
                        actor_seat: seat_no,
                        street: Street::Preflop,
                        action: ActionKind::PostBb,
                        amount: amt,
                        is_raise_to: false,
                        is_allin_marked: ai,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("posts small & big blinds ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    let ai_tag = rest.contains("ALLIN") || rest.contains("all-in");
                    let live = hdr.bb_units.min(amt);
                    let dead = (amt - live).max(0);
                    if dead > 0 {
                        let add_d = dead.min(rem_stacks[sidx]);
                        rem_stacks[sidx] -= add_d;
                        total_put[sidx] += add_d;
                        let ai = (live == 0 && ai_tag) || rem_stacks[sidx] == 0;
                        if ai {
                            had_allin = true;
                        }
                        let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostDead, dead);
                        ev.is_allin_marked = ai;
                        events.push(ev);
                    }
                    if live > 0 {
                        let add_l = live.min(rem_stacks[sidx]);
                        rem_stacks[sidx] -= add_l;
                        street_put[sidx] += add_l;
                        total_put[sidx] += add_l;
                        let ai = ai_tag || rem_stacks[sidx] == 0;
                        if ai {
                            had_allin = true;
                        }
                        let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostBb, live);
                        ev.is_allin_marked = ai;
                        events.push(ev);
                    }
                }
                continue;
            }
            if let Some(rest) = act_trim
                .strip_prefix("STRADDLE ")
                .or_else(|| act_trim.strip_prefix("posts straddle "))
            {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    straddle_units = straddle_units.max(amt);
                    let ai = rest.contains("ALLIN")
                        || rest.contains("all-in")
                        || rem_stacks[sidx] == 0;
                    if ai {
                        had_allin = true;
                    }
                    let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostStraddle, amt);
                    ev.is_allin_marked = ai;
                    events.push(ev);
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("calls ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    if second_flop_seen && current_street == Street::Flop {
                        actions_after_second_flop = true;
                    }
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    let ai = rest.contains("all-in") || rest.contains("ALLIN") || rem_stacks[sidx] == 0;
                    if ai {
                        had_allin = true;
                    }
                    events.push(RawEvent {
                        actor_seat: seat_no,
                        street: current_street,
                        action: ActionKind::Call,
                        amount: amt,
                        is_raise_to: false,
                        is_allin_marked: ai,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("bets ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    if second_flop_seen && current_street == Street::Flop {
                        actions_after_second_flop = true;
                    }
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    let ai = rest.contains("all-in") || rest.contains("ALLIN") || rem_stacks[sidx] == 0;
                    if ai {
                        had_allin = true;
                    }
                    events.push(RawEvent {
                        actor_seat: seat_no,
                        street: current_street,
                        action: ActionKind::Bet,
                        amount: amt,
                        is_raise_to: false,
                        is_allin_marked: ai,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("raises ") {
                if let Some(to_pos) = rest.find(" to ") {
                    let after_to = &rest[to_pos + 4..];
                    if let Some(to_amt) = parse_leading_units(after_to) {
                        seat_active[sidx] = true;
                        if second_flop_seen && current_street == Street::Flop {
                            actions_after_second_flop = true;
                        }
                        let desired_add = (to_amt - street_put[sidx]).max(0);
                        let add = desired_add.min(rem_stacks[sidx]);
                        rem_stacks[sidx] -= add;
                        street_put[sidx] += add;
                        total_put[sidx] += add;
                        let ai = after_to.contains("all-in")
                            || after_to.contains("ALLIN")
                            || rem_stacks[sidx] == 0;
                        if ai {
                            had_allin = true;
                        }
                        events.push(RawEvent {
                            actor_seat: seat_no,
                            street: current_street,
                            action: ActionKind::Raise,
                            amount: to_amt,
                            is_raise_to: true,
                            is_allin_marked: ai,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        });
                    }
                } else if let Some(add_amt) = parse_leading_units(rest) {
                    // H2N4 CoinPoker format: `raises ₮956.65 and is all-in` (no `to`, incremental chips added)
                    seat_active[sidx] = true;
                    if second_flop_seen && current_street == Street::Flop {
                        actions_after_second_flop = true;
                    }
                    let add = add_amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    let ai = rest.contains("all-in")
                        || rest.contains("ALLIN")
                        || rem_stacks[sidx] == 0;
                    if ai {
                        had_allin = true;
                    }
                    events.push(RawEvent {
                        actor_seat: seat_no,
                        street: current_street,
                        action: ActionKind::Raise,
                        amount: add_amt,
                        is_raise_to: false,
                        is_allin_marked: ai,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("ALLIN ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    had_allin = true;
                    if second_flop_seen && current_street == Street::Flop {
                        actions_after_second_flop = true;
                    }
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    events.push(RawEvent {
                        actor_seat: seat_no,
                        street: current_street,
                        action: ActionKind::AllIn,
                        amount: amt,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("RETURN ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    rem_stacks[sidx] += amt;
                    street_put[sidx] = (street_put[sidx] - amt).max(0);
                    total_returned += amt;
                    events.push(RawEvent::simple(
                        seat_no,
                        current_street,
                        ActionKind::UncalledReturn,
                        amt,
                    ));
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("shows ") {
                seat_active[sidx] = true;
                let hc = HoleCards::parse_tokens(rest);
                if !hc.is_empty() {
                    merge_hole_cards(&mut seats[sidx].hole_cards, hc);
                }
                seats[sidx].showed_hand = true;
                let show_street = if total_collected > 0 || !cashouts.is_empty() {
                    Street::Showdown
                } else {
                    current_street
                };
                let key = (sidx, showdown_board_idx);
                if !seen_show_on_board.contains(&key) {
                    seen_show_on_board.push(key);
                    events.push(RawEvent {
                        actor_seat: seat_no,
                        street: show_street,
                        action: ActionKind::Show,
                        amount: 0,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: showdown_board_idx,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                continue;
            }
            if act_trim.starts_with("mucks") {
                seat_active[sidx] = true;
                seats[sidx].mucked_hand = true;
                let show_street = if total_collected > 0 || !cashouts.is_empty() {
                    Street::Showdown
                } else {
                    current_street
                };
                events.push(RawEvent::simple(
                    seat_no,
                    show_street,
                    ActionKind::Muck,
                    0,
                ));
                continue;
            }
            continue;
        }

        // `<name> collected ...` or `<name> cashed out ...`
        if let Some((sidx, tail)) = split_actor_space(l, &seats) {
            let seat_no = seats[sidx].seat_no;
            if let Some(rest) = tail.strip_prefix("collected ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    if amt > 0 {
                        total_collected += amt;
                        let is_side_pot = contains_ascii_ci(rest, b"side pot");
                        let bidx = if contains_ascii_ci(rest, b"board 3")
                            || (!is_side_pot && contains_ascii_ci(rest, b"pot-3"))
                        {
                            2
                        } else if contains_ascii_ci(rest, b"board 2")
                            || (!is_side_pot && contains_ascii_ci(rest, b"pot-2"))
                        {
                            1
                        } else {
                            showdown_board_idx
                        };
                        events.push(RawEvent {
                            actor_seat: seat_no,
                            street: Street::Showdown,
                            action: ActionKind::Collect,
                            amount: amt,
                            is_raise_to: false,
                            is_allin_marked: false,
                            board_idx: bidx,
                            time_ms: 0,
                            synthesized: false,
                        });
                    }
                }
                continue;
            }
            if let Some(rest) = tail.strip_prefix("cashed out the hand for ") {
                let payout = parse_leading_units(rest).unwrap_or(0);
                let fee = rest
                    .find("Cash Out Fee ")
                    .and_then(|p| parse_leading_units(&rest[p + "Cash Out Fee ".len()..]))
                    .unwrap_or(0);
                seat_active[sidx] = true;
                cashouts.push((sidx, payout, fee));
                continue;
            }
        }
    }

    if actions_after_second_flop {
        is_two_boards = true;
    }

    // Detect PLO5 / PLO6 from hole card lengths if header said generic PLO
    let max_hole = seats.iter().map(|s| s.hole_cards.len).max().unwrap_or(0);
    if hdr.game_type == GameType::Plo4 {
        if max_hole == 5 {
            hdr.game_type = GameType::Plo5;
        } else if max_hole == 6 {
            hdr.game_type = GameType::Plo6;
        }
    }

    // Summary collect fallback: CPR/CoinPoker converters sometimes write `collected 0` or omit body
    // `collected` lines while recording accurate `collected (X)` / `won (X)` in `*** SUMMARY ***`.
    // Only apply when total body collects == 0, no cashouts, and Summary sum reconciles with net pot.
    let sum_put_in: Units = total_put[..n].iter().sum();
    if total_collected == 0 && cashouts.is_empty() && !summary_collects.is_empty() {
        let expected_pot =
            (sum_put_in - total_returned - rake_units - splash_fee_units - jackpot_units).max(0);
        let summary_sum: Units = summary_collects.iter().map(|&(_, a)| a).sum();
        if summary_sum > 0 && (expected_pot - summary_sum).abs() <= 150 {
            for (sidx, amt) in summary_collects {
                seat_active[sidx] = true;
                total_collected += amt;
                events.push(RawEvent {
                    actor_seat: seats[sidx].seat_no,
                    street: Street::Showdown,
                    action: ActionKind::Collect,
                    amount: amt,
                    is_raise_to: false,
                    is_allin_marked: false,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                });
            }
        }
    }

    // Only mark Hero when a single seat received dealt cards (never mark multiple seats or a villain literally named "Hero").
    if dealt_with_cards_count == 1 {
        if let Some(sidx) = last_dealt_idx {
            seats[sidx].is_hero = true;
        }
    }

    // Reconcile SPLASH dropped & Cashout with strict chip conservation:
    // - In CoinPoker Cash, `SPLASH dropped` is paid to the winner outside `collected`, so
    //   `total_put_in - total_returned - total_collected - rake - splash_fee == 0`.
    //   If a variant includes splash inside `collected`, `splash_dropped_units = splash_dropped_seen`.
    let base_net_pot = sum_put_in - total_returned;
    let pot_after_fees = base_net_pot - rake_units - splash_fee_units - jackpot_units;

    let mut splash_dropped_units: Units = 0;
    if splash_dropped_seen > 0 {
        let diff_without_drop = (pot_after_fees - total_collected).abs();
        let diff_with_drop = (pot_after_fees + splash_dropped_seen - total_collected).abs();
        if diff_with_drop < diff_without_drop {
            splash_dropped_units = splash_dropped_seen;
        }
    } else if rake_units < 0 {
        // HisHands CoinPoker miner omits `SPLASH dropped` lines and writes negative `Rake`
        // equal to `true_rake - splash_dropped` (e.g. `Total pot ₮190 | Rake ₮-26` for a ₮30 drop & ₮4 rake).
        // When `Total pot > base_net_pot` and `total_collected <= Total pot`, recover BOTH exact positive
        // `splash_dropped_units` and positive `rake_units` so All-in EV and Rake stats are 100% exact!
        if let Some(reported) = total_pot_reported {
            let inferred_drop = reported - base_net_pot;
            let inferred_rake = reported - total_collected - splash_fee_units - jackpot_units;
            if inferred_drop > 0
                && inferred_rake >= 0
                && (inferred_rake - inferred_drop - rake_units).abs() <= 100
            {
                splash_dropped_units = inferred_drop;
                rake_units = inferred_rake;
            }
        }
    }

    let pot_after_fees = base_net_pot - rake_units - splash_fee_units - jackpot_units;

    let mut cashout_fee_units: Units = 0;
    let remaining_gap = (pot_after_fees + splash_dropped_units) - total_collected;
    let saw_cashout_keyword = contains_ascii_ci(raw_hand, b"cashout")
        || contains_ascii_ci(raw_hand, b"cashed out")
        || contains_ascii_ci(raw_hand, b"insurance");
    if !cashouts.is_empty() {
        // Explicit EV Cashout lines (winner or loser): always emit CashOut and close balance cleanly
        let explicit_payout: Units = cashouts.iter().map(|&(_, p, _)| p).sum();
        let explicit_fee_sum: Units = cashouts.iter().map(|&(_, _, f)| f).sum();
        for &(sidx, payout, _) in &cashouts {
            if payout > 0 {
                events.push(RawEvent::simple(
                    seats[sidx].seat_no,
                    Street::Showdown,
                    ActionKind::CashOut,
                    payout,
                ));
            }
        }
        let delta = remaining_gap - explicit_payout;
        if delta >= -explicit_payout - 150
            && delta <= (pot_after_fees + splash_dropped_units).max(0) + 150
            && (total_collected > 0
                || explicit_fee_sum == 0
                || explicit_payout + explicit_fee_sum <= pot_after_fees + splash_dropped_units + 150)
        {
            cashout_fee_units = delta;
        }
    } else if saw_cashout_keyword && remaining_gap > 100 && had_allin && total_collected > 0 {
        if let Some(reported) = total_pot_reported {
            let pot_check = (base_net_pot + splash_dropped_seen - reported).abs();
            if pot_check <= 150 {
                cashout_fee_units = remaining_gap;
            }
        }
    }

    // Keep only seats that actually participated (posted, acted, dealt, showed/mucked, returned, or collected),
    // while preserving `is_sitting_out` for ante-only sitting-out players with zero voluntary/blind actions.
    let active_seats: Vec<RawSeat> = seats
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| seat_active[i])
        .map(|(i, mut s)| {
            let had_non_ante = events.iter().any(|e| {
                e.actor_seat == s.seat_no
                    && !matches!(
                        e.action,
                        ActionKind::PostAnte
                            | ActionKind::Collect
                            | ActionKind::CashOut
                            | ActionKind::SplashDrop
                            | ActionKind::ObserverEnter
                            | ActionKind::ObserverSitDown
                            | ActionKind::ObserverBuyin
                    )
            });
            s.is_sitting_out = orig_sitting_out[i] && !had_non_ante;
            s
        })
        .collect();
    if active_seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    let format = if hdr.is_tournament {
        detect_tournament_format_canonical(
            Room::CoinPoker,
            &hdr.title,
            "",
            active_seats.iter().any(|s| s.bounty > 0),
            hdr.bounty_pool_cents,
        )
    } else {
        GameFormat::Cash
    };

    Ok(RawParsedHand {
        room: Room::CoinPoker,
        room_hand_id: hdr.room_hand_id,
        tournament_id: hdr.tournament_id,
        table_name,
        game_type: hdr.game_type,
        format,
        currency: hdr.currency,
        table_max,
        button_seat,
        timestamp_utc: hdr.timestamp_utc,
        sb_units: hdr.sb_units,
        bb_units: hdr.bb_units,
        ante_units: hdr.ante_units,
        straddle_units,
        buyin_cents: hdr.buyin_cents,
        bounty_pool_cents: hdr.bounty_pool_cents,
        buyin_currency: hdr.buyin_currency,
        buyin_known: hdr.buyin_known,
        tournament_level: hdr.tournament_level,
        rake_units,
        splash_fee_units,
        splash_dropped_units,
        jackpot_units,
        cashout_fee_units,
        total_pot_reported,
        is_rit,
        is_two_boards,
        is_bomb_pot: hdr.is_bomb_pot,
        fixed_short_bb: false,
        seats: active_seats,
        events,
        boards,
        raw_text: raw_hand.to_owned(),
    })
}

fn parse_showdown_marker(line: &str) -> Option<u8> {
    let trimmed = line.trim();
    match trimmed {
        "*** SHOWDOWN ***" | "*** SHOW DOWN ***" | "*** FIRST SHOWDOWN ***" | "*** FIRST SHOW DOWN ***" => Some(0),
        "*** SECOND SHOWDOWN ***" | "*** SECOND SHOW DOWN ***" => Some(1),
        "*** THIRD SHOWDOWN ***" | "*** THIRD SHOW DOWN ***" => Some(2),
        _ => None,
    }
}

fn parse_street_marker(line: &str) -> Option<(usize, Street, Vec<pd_model::Card>)> {
    let rest = line.strip_prefix("*** ")?;
    let end_stars = rest.find(" ***")?;
    let label = &rest[..end_stars];
    let cards_part = &rest[end_stars + 4..];

    let (bidx, st_label) = if let Some(r) = label.strip_prefix("FIRST ") {
        (0usize, r)
    } else if let Some(r) = label.strip_prefix("SECOND ") {
        (1usize, r)
    } else if let Some(r) = label.strip_prefix("THIRD ") {
        (2usize, r)
    } else {
        (0usize, label)
    };

    let street = match st_label {
        "FLOP" => Street::Flop,
        "TURN" => Street::Turn,
        "RIVER" => Street::River,
        _ => return None,
    };
    let cards = parse_bracket_cards(cards_part);
    Some((bidx, street, cards))
}

fn parse_summary_board_line(line: &str) -> Option<(usize, Vec<pd_model::Card>)> {
    let (bidx, rest) = if let Some(r) = line.strip_prefix("FIRST Board ") {
        (0usize, r)
    } else if let Some(r) = line.strip_prefix("SECOND Board ") {
        (1usize, r)
    } else if let Some(r) = line.strip_prefix("THIRD Board ") {
        (2usize, r)
    } else if let Some(r) = line.strip_prefix("Board ") {
        (0usize, r)
    } else {
        return None;
    };
    Some((bidx, parse_bracket_cards(rest)))
}

fn parse_summary_seat_cards(line: &str, seats: &[RawSeat]) -> Option<(usize, HoleCards, bool, bool)> {
    let rest = line.strip_prefix("Seat ")?;
    let colon = rest.find(": ")?;
    let seat_no: u8 = rest[..colon].trim().parse().ok()?;
    let sidx = seats.iter().position(|s| s.seat_no == seat_no)?;
    let tail = &rest[colon + 2..];
    if let Some(pos) = tail.find("showed [") {
        let hc = HoleCards::parse_tokens(&tail[pos + 7..]);
        return Some((sidx, hc, true, false));
    }
    if let Some(pos) = tail.find("mucked [") {
        let hc = HoleCards::parse_tokens(&tail[pos + 7..]);
        return Some((sidx, hc, false, true));
    }
    if tail.contains(" mucked") {
        return Some((sidx, HoleCards::EMPTY, false, true));
    }
    None
}

fn parse_summary_seat_won(line: &str, seats: &[RawSeat]) -> Option<(usize, Units)> {
    let rest = line.strip_prefix("Seat ")?;
    let colon = rest.find(": ")?;
    let seat_no: u8 = rest[..colon].trim().parse().ok()?;
    let sidx = seats.iter().position(|s| s.seat_no == seat_no)?;
    let tail = &rest[colon + 2..];
    let after_nick = tail
        .strip_prefix(seats[sidx].player_name.as_str())
        .unwrap_or(tail);
    for marker in [" collected (", " won ("] {
        if let Some(pos) = after_nick.find(marker) {
            let inside = &after_nick[pos + marker.len()..];
            if let Some(amt) = parse_leading_units(inside) {
                if amt > 0 {
                    return Some((sidx, amt));
                }
            }
        }
    }
    None
}
