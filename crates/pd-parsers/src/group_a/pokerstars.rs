//! PokerStars (+ Zoom Cash/MTT + Home Games + PKO + RIT + Cashout) and ClawPoker parser.
//!
//! Carefully yields foreign `PokerStars Hand #`-formatted room exports (`GG `, `CPR_`, `WPN_`,
//! `IP_`, `CHC_`, `BON `, `WPT_`, `WPTG_`, `PKNG_`, `CGG_`, `SPMA_`, `PPP_`, `PDOM_`, `XPK_`, `VBET_`, `PBRS_`, and GG `| Jackpot`/`Bingo`)
//! to their dedicated room parsers in `group_a` and `group_b`.

use pd_model::{
    parse_units, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards, QuarantineReason,
    RawEvent, RawParsedHand, RawSeat, Room, Street, Units,
};

use crate::group_a::ps_common::{
    build_exact_layers_and_collected, classify_collect_pot_bucket, compute_nlh_showdown_ranks,
    contains_ascii_ci, detect_currency, detect_game_type, extract_header_timestamp,
    extract_table_name_fast, find_seat_by_name, is_converted_room_table, is_foreign_ps_table_prefix,
    level_and_stakes, merge_hole_cards, parse_bracket_cards, parse_leading_units,
    parse_ps_seat_line, parse_ps_table_line, parse_stakes_parens, parse_summary_pot_line_strict,
    record_collect_bucket, split_actor_colon, split_actor_space, validate_reported_pot_and_buckets,
    CollectPotBucket, StreetProgression, SummaryPotLine,
};
use crate::tournament_meta::{
    detect_tournament_format_canonical, is_pokerstars_spin_and_go, parse_tournament_buyin,
};
use crate::RoomParser;

pub struct PokerStarsParser;

impl RoomParser for PokerStarsParser {
    fn room(&self) -> Room {
        Room::PokerStars
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let first = raw_hand
            .lines()
            .next()
            .unwrap_or("")
            .trim_start_matches('\u{FEFF}');
        let is_ps_or_claw = first.starts_with("PokerStars Hand #")
            || first.starts_with("PokerStars Zoom Hand #")
            || first.starts_with("PokerStars Home Game Hand #")
            || first.starts_with("PokerStars Game #")
            || first.starts_with("ClawPoker Hand #");
        if !is_ps_or_claw {
            return false;
        }
        if first.contains("WPT ")
            || first.contains("WPT_")
            || first.contains("WPTGlobal")
            || first.contains('₮')
        {
            return false;
        }
        if let Some(t) = extract_table_name_fast(raw_hand) {
            if is_foreign_ps_table_prefix(t) {
                return false;
            }
        }
        // GGPoker H2N3 converted files carry Jackpot/Bingo/Fortune summary columns even if table wasn't prefixed.
        // Scan only the summary section (typically the last ~250 bytes) instead of scanning the full hand 3x.
        if let Some(spos) = raw_hand.rfind("*** SUMMARY ***") {
            let tail = &raw_hand[spos..];
            if tail.contains("| Jackpot ") || tail.contains("| Bingo ") || tail.contains("| Fortune ") {
                return false;
            }
        }
        true
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        parse_pokerstars_hand(raw_hand)
    }
}

fn parse_pokerstars_hand(raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
    let mut lines = super::ps_common::hand_lines(raw_hand).peekable();
    let (Some(head), Some(table), Some(_)) = (lines.next(), lines.next(), lines.peek()) else {
        return Err(QuarantineReason::ParseError("pokerstars: too few lines".into()));
    };

    let head = head.trim_start_matches('\u{FEFF}').trim();
    let is_claw_header = head.starts_with("ClawPoker Hand #");
    let is_zoom_header = head.starts_with("PokerStars Zoom Hand #")
        || head.contains("Zoom Tournament #")
        || head.contains("Zoom Hand #");

    let hash_pos = head
        .find("Hand #")
        .or_else(|| head.find("Game #"))
        .ok_or_else(|| QuarantineReason::ParseError("pokerstars: missing Hand #".into()))?;
    let after_hash = &head[hash_pos + 6..];
    let colon_pos = after_hash
        .find(':')
        .ok_or_else(|| QuarantineReason::ParseError("pokerstars: missing colon after id".into()))?;
    let room_hand_id = after_hash[..colon_pos].trim().to_owned();
    let rest = after_hash[colon_pos + 1..].trim();

    let mut is_tournament = false;
    let mut tournament_id: Option<String> = None;
    let mut buyin_cents: i32 = 0;
    let mut bounty_pool_cents: i32 = 0;
    let mut buyin_currency = Currency::Chips;
    let mut buyin_known = false;
    let mut title = rest;

    if let Some(tpos) = rest.find("Tournament #") {
        is_tournament = true;
        let (tid, after_t) = crate::tournament_meta::split_tournament_header(
            &rest[tpos + "Tournament #".len()..],
        );
        tournament_id = Some(tid.to_owned());
        let pb = parse_tournament_buyin(after_t);
        buyin_cents = pb.buyin_cents;
        bounty_pool_cents = pb.bounty_pool_cents;
        buyin_currency = pb.currency;
        buyin_known = pb.known;
        title = after_t;
    }

    let (tournament_level, stakes) = level_and_stakes(rest);

    if let Some(variant) = detect_unsupported_ps_variant(rest) {
        return Err(QuarantineReason::ParseError(format!(
            "pokerstars: unsupported game variant ({variant}) in `{head}`"
        )));
    }
    let (sb_units, bb_units, mut ante_units, stakes_slice) = find_stakes_parens(stakes)
        .or_else(|| find_stakes_parens(rest))
        .ok_or_else(|| QuarantineReason::ParseError(format!("pokerstars: cannot parse stakes in `{head}`")))?;
    let mut game_type = detect_game_type(rest);
    let currency = detect_currency(stakes_slice, is_tournament);
    let timestamp_utc = extract_header_timestamp(rest);

    let (table_name, table_max, button_seat) = parse_ps_table_line(table.trim())
        .unwrap_or_else(|| (String::new(), 9, 0));

    // Parse seat lines (preserving exact nicknames including leading/trailing spaces like " LeadSpace1")
    let mut seats: Vec<RawSeat> = Vec::new();
    while let Some(s) = lines.peek().and_then(|line| parse_ps_seat_line(line)) {
        seats.push(s);
        lines.next();
    }
    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    let is_claw = is_claw_header || seats.iter().any(|s| s.player_name.starts_with("CLAW_"));
    let room = if is_claw {
        Room::ClawPoker
    } else {
        Room::PokerStars
    };

    let n = seats.len();
    let mut seat_active = vec![false; n];
    let mut seat_folded = vec![false; n];
    let mut posted_sb_ev: Vec<Option<(usize, Units)>> = vec![None; n];
    let mut posted_bb_seat = vec![false; n];
    let mut any_sb_posted = false;
    let mut seen_hole_cards = false;
    let mut rem_stacks: Vec<Units> = seats.iter().map(|s| s.starting_stack.max(0)).collect();
    let mut street_put = vec![0 as Units; n];
    let mut total_put = vec![0 as Units; n];
    let mut total_returned: Units = 0;
    let mut total_collected: Units = 0;

    let mut events: Vec<RawEvent> = Vec::new();
    let mut boards = BoardSet::EMPTY;
    let mut street_prog = StreetProgression::default();
    let mut current_street = Street::Preflop;
    let mut showdown_board_idx: u8 = 0;
    let mut in_summary = false;

    let mut straddle_units: Units = 0;
    let mut rake_units: Units = 0;
    let mut splash_fee_units: Units = 0;
    let mut jackpot_units: Units = 0;
    let mut summary_pot = SummaryPotLine::default();
    let mut collect_buckets: Vec<((u8, CollectPotBucket), Units, u32)> = Vec::new();
    let mut seat_collects: Vec<(u8, CollectPotBucket, usize, Units)> = Vec::new();
    let mut is_rit = false;
    let mut cashouts: Vec<(usize, Units, Units)> = Vec::new();
    let mut seen_show: Vec<(usize, u8)> = Vec::new();

    for raw_l in lines {
        let l = raw_l.trim_end_matches('\r');
        // Trim only trailing spaces — NEVER trim leading spaces because nicknames can start with spaces!
        let l = l.trim_end();
        if l.is_empty() {
            continue;
        }

        if l == "*** SUMMARY ***" {
            in_summary = true;
            continue;
        }

        if in_summary {
            if l.len() >= 10 && l[..10].eq_ignore_ascii_case("total pot ") {
                if summary_pot.total_pot.is_some() {
                    if !matches!(summary_pot.total_pot, Some(Err(_))) {
                        summary_pot.total_pot = Some(Err("duplicate Total pot line".to_string()));
                    }
                    continue;
                }
                let sp = parse_summary_pot_line_strict(l);
                rake_units = sp.rake;
                splash_fee_units = sp.splash_fee;
                jackpot_units = sp.jackpot;
                summary_pot = sp;
                continue;
            }
            if l.starts_with("Hand was run ") {
                if l.contains("twice") || l.contains("two times") || l.contains("three times") {
                    is_rit = true;
                }
                continue;
            }
            if let Some((bidx, cards)) = parse_ps_summary_board(l) {
                if !cards.is_empty() && boards.lens[bidx] < cards.len() as u8 {
                    boards.set_board(bidx, &cards);
                }
                if bidx >= 1 && !cards.is_empty() {
                    is_rit = true;
                }
                continue;
            }
            if l.starts_with("Seat ") {
                if let Some((sidx, hc, showed, mucked)) = parse_ps_summary_seat(l, &seats) {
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
            }
            continue;
        }

        // Street markers
        if l.starts_with("*** ") {
            if l == "*** HOLE CARDS ***" {
                street_prog.on_hole_cards()?;
                current_street = Street::Preflop;
                seen_hole_cards = true;
                continue;
            }
            if let Some(bidx) = parse_ps_showdown(l) {
                street_prog.on_showdown(bidx as usize)?;
                current_street = Street::Showdown;
                showdown_board_idx = bidx;
                if bidx >= 1 {
                    is_rit = true;
                }
                continue;
            }
            if let Some((bidx, st, cards)) = parse_ps_street(l) {
                if bidx >= 1 {
                    is_rit = true;
                }
                street_prog.apply_street_board(bidx, st, &cards, &mut boards)?;
                if bidx == 0 && st != current_street {
                    current_street = st;
                    street_put.fill(0);
                }
                continue;
            }
            continue;
        }

        // `Dealt to <name> [c1 c2 ...]`
        if let Some(rest) = l.strip_prefix("Dealt to ") {
            if let Some(bpos) = rest.rfind(" [") {
                let name = &rest[..bpos];
                let cards_part = &rest[bpos + 1..];
                if let Some(sidx) = find_seat_by_name(&seats, name) {
                    let hc = HoleCards::parse_tokens(cards_part);
                    if !hc.is_empty() {
                        merge_hole_cards(&mut seats[sidx].hole_cards, hc);
                        seats[sidx].is_hero = true;
                        seat_active[sidx] = true;
                    }
                }
            }
            continue;
        }

        // `Uncalled bet (X) returned to <name>` (preserving leading space in `<name>`)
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
                if !seat_folded[sidx] {
                    seat_folded[sidx] = true;
                    seat_active[sidx] = true;
                    events.push(RawEvent::simple(seat_no, current_street, ActionKind::Fold, 0));
                }
                continue;
            }
            if act_trim == "checks" {
                seat_active[sidx] = true;
                events.push(RawEvent::simple(seat_no, current_street, ActionKind::Check, 0));
                continue;
            }
            if let Some(rest) = act_trim
                .strip_prefix("posts the ante ")
                .or_else(|| act_trim.strip_prefix("posts ante "))
            {
                let amt = parse_leading_units(rest).unwrap_or(0);
                seat_active[sidx] = true;
                if amt > 0 {
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    total_put[sidx] += add;
                    ante_units = ante_units.max(amt);
                    let ai = rest.contains("all-in")
                        || rest.contains("reached the")
                        || rem_stacks[sidx] == 0;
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
                    total_put[sidx] += add;
                    let ai = rest.contains("all-in")
                        || rest.contains("reached the")
                        || rem_stacks[sidx] == 0;
                    // If another seat already posted the live SB, a second `posts small blind`
                    // (e.g. CO posting missed dead SB in 2022 GG->PS exports) is a DEAD blind!
                    if any_sb_posted {
                        events.push(RawEvent {
                            actor_seat: seat_no,
                            street: Street::Preflop,
                            action: ActionKind::PostDead,
                            amount: amt,
                            is_raise_to: false,
                            is_allin_marked: ai,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        });
                    } else {
                        any_sb_posted = true;
                        street_put[sidx] += add;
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
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("posts big blind ") {
                if seen_hole_cards && posted_bb_seat[sidx] {
                    continue;
                }
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    // Missed-blind post split across two lines (`posts small blind` + `posts big blind`
                    // by the same seat, e.g. 2022 GG->PS converters): the prior SB is a DEAD blind,
                    // NOT part of live `street_put`!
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
                    let ai = rest.contains("all-in")
                        || rest.contains("reached the")
                        || rem_stacks[sidx] == 0;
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
                    let ai_tag = rest.contains("all-in") || rest.contains("reached the");
                    let live = bb_units.min(amt);
                    let dead = (amt - live).max(0);
                    if dead > 0 {
                        let add_d = dead.min(rem_stacks[sidx]);
                        rem_stacks[sidx] -= add_d;
                        total_put[sidx] += add_d;
                        let ai = (live == 0 && ai_tag) || rem_stacks[sidx] == 0;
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
                        let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostBb, live);
                        ev.is_allin_marked = ai;
                        events.push(ev);
                    }
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("posts dead blind ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    total_put[sidx] += add;
                    let ai = rest.contains("all-in")
                        || rest.contains("reached the")
                        || rem_stacks[sidx] == 0;
                    let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostDead, amt);
                    ev.is_allin_marked = ai;
                    events.push(ev);
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("posts straddle ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    straddle_units = straddle_units.max(amt);
                    let ai = rest.contains("all-in")
                        || rest.contains("reached the")
                        || rem_stacks[sidx] == 0;
                    let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostStraddle, amt);
                    ev.is_allin_marked = ai;
                    events.push(ev);
                }
                continue;
            }
            if let Some(rest) = act_trim.strip_prefix("calls ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    let ai = rest.contains("all-in")
                        || rest.contains("reached the")
                        || rem_stacks[sidx] == 0;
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
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    let ai = rest.contains("all-in")
                        || rest.contains("reached the")
                        || rem_stacks[sidx] == 0;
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
                        let desired_add = (to_amt - street_put[sidx]).max(0);
                        let add = desired_add.min(rem_stacks[sidx]);
                        rem_stacks[sidx] -= add;
                        street_put[sidx] += add;
                        total_put[sidx] += add;
                        let ai = after_to.contains("all-in")
                            || after_to.contains("reached the")
                            || rem_stacks[sidx] == 0;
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
                    seat_active[sidx] = true;
                    let add = add_amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    let ai = rest.contains("all-in")
                        || rest.contains("reached the")
                        || rem_stacks[sidx] == 0;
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
                if !seen_show.contains(&key) {
                    seen_show.push(key);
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

        // `<name> collected X from ...` or `<name> cashed out ...`
        if let Some((sidx, tail)) = split_actor_space(l, &seats) {
            let seat_no = seats[sidx].seat_no;
            if let Some(rest) = tail.strip_prefix("collected ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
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
                    let bucket = classify_collect_pot_bucket(rest);
                    record_collect_bucket(&mut collect_buckets, bidx, bucket, amt, sidx);
                    seat_collects.push((bidx, bucket, sidx, amt));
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

    // Reconcile cashout if uncollected gap exists
    let sum_put_in: Units = total_put.iter().sum();
    let base_net_pot = sum_put_in - total_returned;
    let pot_after_fees = base_net_pot - rake_units - splash_fee_units - jackpot_units;
    let remaining_gap = pot_after_fees - total_collected;
    let mut cashout_fee_units: Units = 0;

    if !cashouts.is_empty() {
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
            && delta <= pot_after_fees.max(0) + 150
            && (total_collected > 0
                || explicit_fee_sum == 0
                || explicit_payout + explicit_fee_sum <= pot_after_fees + 150)
        {
            cashout_fee_units = delta;
        }
    }

    let max_hole = seats.iter().map(|s| s.hole_cards.len).max().unwrap_or(0);
    if game_type == GameType::Plo4 {
        if max_hole == 5 {
            game_type = GameType::Plo5;
        } else if max_hole == 6 {
            game_type = GameType::Plo6;
        }
    }

    let total_seated_chips: i128 = seats.iter().map(|s| s.starting_stack as i128).sum();
    let (exact_layers, collected_by_seat) =
        build_exact_layers_and_collected(&seats, &events, &total_put);
    let nlh_showdown_ranks = compute_nlh_showdown_ranks(game_type, &seats, &boards, is_rit);

    // Keep only seats that actually participated (posted, acted, dealt, showed/mucked, returned, or collected).
    let active_seats: Vec<RawSeat> = seats
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| seat_active[i])
        .map(|(_, mut s)| {
            s.is_sitting_out = false;
            s
        })
        .collect();
    if active_seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    let has_bounty = active_seats.iter().any(|s| s.bounty > 0);
    let mut format = if is_tournament {
        detect_tournament_format_canonical(room, title, "", has_bounty, bounty_pool_cents)
    } else if is_zoom_header {
        GameFormat::SnapZoom
    } else {
        GameFormat::Cash
    };
    if format == GameFormat::Mtt
        && is_pokerstars_spin_and_go(
            room,
            rest,
            &table_name,
            table_max,
            tournament_id.as_deref(),
            total_seated_chips,
        )
    {
        format = GameFormat::BlastSpin;
    }

    if !is_converted_room_table(&table_name) {
        if let Some(err_msg) = summary_pot.first_error() {
            return Err(pd_model::QuarantineReason::ParseError(err_msg));
        }
    }

    if cashouts.is_empty() && !is_converted_room_table(&table_name) {
        validate_reported_pot_and_buckets(
            &summary_pot,
            &exact_layers,
            &collected_by_seat,
            base_net_pot,
            rake_units,
            splash_fee_units,
            jackpot_units,
            0,
            is_rit,
            boards.lens[1] > 0,
            format.chip_tolerance(bb_units),
            bb_units,
            &collect_buckets,
            &seat_collects,
            nlh_showdown_ranks.as_deref(),
            false,
        )?;
    }
    let total_pot_reported = summary_pot.total_pot.and_then(Result::ok);

    Ok(RawParsedHand {
        room,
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
        straddle_units,
        buyin_cents,
        bounty_pool_cents,
        buyin_currency,
        buyin_known,
        tournament_level,
        rake_units,
        splash_fee_units,
        splash_dropped_units: 0,
        jackpot_units,
        cashout_fee_units,
        total_pot_reported,
        is_rit,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: active_seats,
        events,
        boards,
        raw_text: raw_hand.to_owned(),
    })
}

fn detect_unsupported_ps_variant(rest: &str) -> Option<&'static str> {
    let before_ts = rest
        .find(" - 20")
        .or_else(|| rest.find(" - 19"))
        .map_or(rest, |i| &rest[..i]);
    let lo = before_ts.to_ascii_lowercase();
    for (needle, label) in [
        ("2-7 triple draw", "2-7 Triple Draw"),
        ("triple draw", "Triple Draw"),
        ("2-7 single draw", "2-7 Single Draw"),
        ("single draw", "Single Draw"),
        ("5-card draw", "5-Card Draw"),
        ("5 card draw", "5 Card Draw"),
        ("five card draw", "Five Card Draw"),
        ("badugi", "Badugi"),
        ("7 card stud hi/lo", "7 Card Stud Hi/Lo"),
        ("7 card stud", "7 Card Stud"),
        ("7-card stud", "7-Card Stud"),
        ("seven card stud", "Seven Card Stud"),
        ("stud hi/lo", "Stud Hi/Lo"),
        ("stud h/l", "Stud H/L"),
        ("razz", "Razz"),
        ("courchevel", "Courchevel"),
        ("omaha hi/lo", "Omaha Hi/Lo"),
        ("omaha hi-lo", "Omaha Hi/Lo"),
        ("omaha h/l", "Omaha H/L"),
        ("8-game", "8-Game"),
        ("fixed limit", "Fixed Limit"),
    ] {
        if lo.contains(needle) {
            return Some(label);
        }
    }
    if lo.contains("horse (") || lo.starts_with("horse ") || lo.contains(" horse -") {
        return Some("HORSE");
    }
    for (pat, label) in [
        ("hold'em limit", "Limit Hold'em"),
        ("holdem limit", "Limit Hold'em"),
        ("limit hold'em", "Limit Hold'em"),
        ("limit holdem", "Limit Hold'em"),
    ] {
        let mut scan_from = 0usize;
        while let Some(rel) = lo[scan_from..].find(pat) {
            let pos = scan_from + rel;
            let prefix = lo[..pos].trim_end();
            let preceded_by_no_or_pot = prefix.ends_with("no")
                || prefix.ends_with("pot")
                || prefix.ends_with("no-")
                || prefix.ends_with("pot-");
            if !preceded_by_no_or_pot {
                return Some(label);
            }
            scan_from = pos + pat.len();
        }
    }
    None
}

fn find_stakes_parens(rest: &str) -> Option<(Units, Units, Units, &str)> {
    let mut scan = rest;
    while let Some(open) = scan.find('(') {
        let after_open = &scan[open + 1..];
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

fn parse_ps_showdown(line: &str) -> Option<u8> {
    match line.trim() {
        "*** SHOW DOWN ***" | "*** SHOWDOWN ***" | "*** FIRST SHOW DOWN ***" | "*** FIRST SHOWDOWN ***" => Some(0),
        "*** SECOND SHOW DOWN ***" | "*** SECOND SHOWDOWN ***" => Some(1),
        "*** THIRD SHOW DOWN ***" | "*** THIRD SHOWDOWN ***" => Some(2),
        _ => None,
    }
}

fn parse_ps_street(line: &str) -> Option<(usize, Street, Vec<pd_model::Card>)> {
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
    Some((bidx, street, parse_bracket_cards(cards_part)))
}

fn parse_ps_summary_board(line: &str) -> Option<(usize, Vec<pd_model::Card>)> {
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

fn parse_ps_summary_seat(line: &str, seats: &[RawSeat]) -> Option<(usize, HoleCards, bool, bool)> {
    let (seat_no, tail) = super::ps_common::split_seat_label(line)?;
    let sidx = seats.iter().position(|s| s.seat_no == seat_no)?;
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
