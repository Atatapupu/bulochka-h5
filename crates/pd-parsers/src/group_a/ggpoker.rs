//! GGPoker hand history parser (PokerCraft `#TM/#RC/#HD/#SG/#AF/#BR/#MB`, H2N4 `GG Network`,
//! and H2N3-converted `Table 'GG ...'`).
//!
//! Handles all real-world GGPoker quirks:
//! - Preserves `"Hero"` identity cleanly with optional `remap_hero_name()` helper (without clobbering
//!   shared-table seats);
//! - `2-max` tables natively (no anonymous-count heuristic bug);
//! - Flip & Go (`posts auto-allin` + 2-board RIT + pineapple `discards [...]`);
//! - 1-card show (`shows [Ah]`);
//! - All-in on blind/ante post (including sitting-out players who posted & went to showdown);
//! - Rush & Cash (`#RC`), Cash (`#HD`), Spin & Gold (`#SG`), All-in or Fold (`#AF`), MTT/PKO (`#TM`);
//! - GG Summary fee breakdown (`Rake`, `Jackpot`, `Bingo`, `Fortune`, `Tax`), `Cash Drop to Pot`,
//!   and EV Cashout (`cashed out` / `Receives Cashout` / `Pays`).

use pd_model::{
    parse_units, ActionKind, BoardSet, Card, Currency, GameFormat, GameType, HoleCards,
    QuarantineReason, RawEvent, RawParsedHand, RawSeat, Room, Street, Units,
};

use crate::group_a::ps_common::{
    build_exact_layers_and_collected, classify_collect_pot_bucket,
    detect_currency, detect_game_type, detect_unknown_actor_collect_or_cashout,
    evaluate_cashout_pot_layers, extract_header_timestamp,
    extract_table_name_fast, find_seat_by_name, is_converted_room_table,
    is_group_a_collect_or_cashout_tail, is_summary_monetary_line, level_and_stakes,
    merge_hole_cards, parse_actor_cashout_line, parse_bracket_cards, parse_collect_board_idx,
    parse_leading_units, parse_ps_seat_line, parse_ps_table_line,
    parse_required_collect_amount_and_validate_tail, parse_stakes_parens, parse_standalone_cashout_record, parse_summary_pot_line_strict,
    reconcile_executed_cashouts, record_collect_bucket, split_actor_colon_action,
    split_actor_space_if, strip_action_keyword_ws,
    validate_reported_pot_and_buckets_with_showdown, CashoutEntry, CollectPotBucket,
    StreetProgression, SummaryPotLine,
};
use crate::tournament_meta::{detect_tournament_format_canonical, parse_tournament_buyin};
use crate::RoomParser;

/// GGPoker parser with optional hero-name remapping (`None` preserves `"Hero"` verbatim).
pub struct GGPokerParser {
    hero_name: Option<String>,
}

impl GGPokerParser {
    pub fn new() -> Self {
        Self { hero_name: None }
    }

    pub fn with_hero_name(hero_name: impl Into<String>) -> Self {
        Self {
            hero_name: Some(hero_name.into()),
        }
    }
}

impl Default for GGPokerParser {
    fn default() -> Self {
        Self::new()
    }
}

/// Optional helper to remap anonymous `"Hero"` seat in a parsed GGPoker hand to the real player nick.
/// Safely skips renaming if `real_hero_name` is empty or already seated at the table.
pub fn remap_hero_name(hand: &mut RawParsedHand, real_hero_name: &str) {
    let target = real_hero_name.trim();
    if target.is_empty() || target == "Hero" {
        return;
    }
    if hand.seats.iter().any(|s| s.player_name == target) {
        return;
    }
    for s in &mut hand.seats {
        if s.player_name == "Hero" {
            s.player_name = target.to_owned();
            s.is_hero = true;
        }
    }
}

impl RoomParser for GGPokerParser {
    fn room(&self) -> Room {
        Room::GGPoker
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let first = raw_hand
            .lines()
            .next()
            .unwrap_or("")
            .trim_start_matches('\u{FEFF}');
        if first.starts_with("GG Network Hand #")
            || first.starts_with("GGPoker Hand #")
            || first.starts_with("PokerOK Hand #")
        {
            return true;
        }
        if first.starts_with("Poker Hand #") {
            if first.contains("WPT ") || first.contains("WPT_") || first.contains("WPTGlobal") {
                return false;
            }
            return !extract_table_name_fast(raw_hand).is_some_and(is_converted_room_table);
        }
        if first.starts_with("PokerStars Hand #") || first.starts_with("PokerStars Game #") {
            if let Some(t) = extract_table_name_fast(raw_hand) {
                if t.starts_with("GG ") {
                    return true;
                }
                if is_converted_room_table(t) {
                    return false;
                }
            }
            if let Some(sum_idx) = raw_hand.rfind("*** SUMMARY ***") {
                let tail = &raw_hand[sum_idx..];
                if tail.contains("| Jackpot ")
                    || tail.contains("| Bingo ")
                    || tail.contains("| Fortune ")
                {
                    return true;
                }
            }
        }
        false
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        let mut hand = parse_gg_hand(raw_hand)?;
        if let Some(ref nick) = self.hero_name {
            remap_hero_name(&mut hand, nick);
        }
        Ok(hand)
    }
}

fn parse_gg_hand(raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
    let mut lines = super::ps_common::hand_lines(raw_hand).peekable();
    let (Some(head), Some(table), Some(_)) = (lines.next(), lines.next(), lines.peek()) else {
        return Err(QuarantineReason::ParseError("ggpoker: too few lines".into()));
    };

    let head = head.trim_start_matches('\u{FEFF}').trim();
    let hash_pos = head
        .find("Hand #")
        .or_else(|| head.find("Game #"))
        .ok_or_else(|| QuarantineReason::ParseError("ggpoker: missing Hand #".into()))?;
    let after_hash = &head[hash_pos + "Hand #".len()..];
    let colon_pos = after_hash
        .find(':')
        .ok_or_else(|| QuarantineReason::ParseError("ggpoker: missing colon after id".into()))?;
    let room_hand_id = after_hash[..colon_pos].trim().to_owned();
    let rest = after_hash[colon_pos + 1..].trim();

    let id_prefix = room_hand_id
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("");
    let is_tourn_prefix = matches!(id_prefix, "TM" | "SG" | "BR" | "MB");
    let mut is_tournament = is_tourn_prefix;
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
    } else if is_tourn_prefix {
        let pb = parse_tournament_buyin(rest);
        buyin_cents = pb.buyin_cents;
        bounty_pool_cents = pb.bounty_pool_cents;
        buyin_currency = pb.currency;
        buyin_known = pb.known;
    }

    let (tournament_level, stakes) = level_and_stakes(rest);

    if let Some(variant) = super::ps_common::detect_unsupported_ps_variant(rest) {
        return Err(QuarantineReason::ParseError(format!(
            "ggpoker: unsupported game variant ({variant}) in `{head}`"
        )));
    }
    let (sb_units, bb_units, mut ante_units, stakes_slice) = find_gg_stakes_parens(stakes)
        .or_else(|| find_gg_stakes_parens(rest))
        .ok_or_else(|| QuarantineReason::ParseError(format!("ggpoker: cannot parse stakes in `{head}`")))?;
    let mut game_type = detect_game_type(rest);
    let currency = detect_currency(stakes_slice, is_tournament);
    let timestamp_utc = extract_header_timestamp(rest);

    let (table_name, table_max, button_seat) =
        parse_ps_table_line(table.trim()).unwrap_or_else(|| (String::new(), 8, 0));

    // Parse seats
    let mut seats: Vec<RawSeat> = Vec::new();
    while let Some(mut s) = lines.peek().and_then(|line| parse_ps_seat_line(line)) {
        if s.player_name == "Hero" {
            s.is_hero = true;
        }
        seats.push(s);
        lines.next();
    }
    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    let n = seats.len();
    let mut seat_active = vec![false; n];
    let mut seat_folded = vec![false; n];
    let mut rem_stacks: Vec<Units> = seats.iter().map(|s| s.starting_stack.max(0)).collect();
    let mut street_put = vec![0 as Units; n];
    let mut total_put = vec![0 as Units; n];
    let mut phantom_blind_posted = vec![0 as Units; n];
    let mut total_returned: Units = 0;
    let mut total_collected: Units = 0;
    let mut saw_zero_collect = false;
    let mut had_allin = false;
    let mut live_sb_seat: Option<u8> = None;

    let mut events: Vec<RawEvent> = Vec::new();
    let mut boards = BoardSet::EMPTY;
    let mut street_prog = StreetProgression::default();
    let mut current_street = Street::Preflop;
    let mut showdown_board_idx: u8 = 0;
    let mut in_summary = false;

    let mut straddle_units: Units = 0;
    let mut rake_units: Units = 0;
    let mut splash_fee_units: Units = 0;
    let mut cash_drop_seen: Units = 0;
    let mut jackpot_units: Units = 0;
    let mut summary_monetary_buf = String::new();
    let mut summary_pot = SummaryPotLine::default();
    let mut collect_buckets: Vec<((u8, CollectPotBucket), Units, u32)> = Vec::new();
    let mut seat_collects: Vec<(u8, CollectPotBucket, usize, Units)> = Vec::new();
    let mut is_rit = false;
    let mut cashouts: Vec<CashoutEntry> = Vec::new();
    let mut seen_show: Vec<(usize, u8)> = Vec::new();
    let mut dealt_with_cards_count = 0usize;
    let mut last_dealt_idx = None;

    for raw_l in lines {
        let l = raw_l.trim_end();
        if l.is_empty() {
            continue;
        }

        if l == "*** SUMMARY ***" {
            in_summary = true;
            continue;
        }

        if in_summary {
            if is_summary_monetary_line(l) {
                if !summary_monetary_buf.is_empty() {
                    summary_monetary_buf.push('\n');
                }
                summary_monetary_buf.push_str(l);
                continue;
            }
            if !l.starts_with("Seat ") {
                if let Some(rec) = parse_standalone_cashout_record(l)? {
                    cashouts.push(CashoutEntry {
                        seat_idx: None,
                        payout: rec.payout,
                        fee: rec.fee,
                        risk: 0,
                        has_explicit_fee: rec.has_explicit_fee,
                    });
                }
            }
            if l.starts_with("Hand was run ") {
                if l.contains("twice") || l.contains("two times") || l.contains("three times") {
                    is_rit = true;
                }
                continue;
            }
            if let Some((bidx, cards)) = parse_gg_summary_board(l) {
                if !cards.is_empty() && boards.lens[bidx] < cards.len() as u8 {
                    boards.set_board(bidx, &cards);
                }
                if bidx >= 1 && !cards.is_empty() {
                    is_rit = true;
                }
                continue;
            }
            if l.starts_with("Seat ") {
                if let Some((sidx, hc, showed, mucked)) = parse_gg_summary_seat(l, &seats) {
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
                continue;
            }
            if let Some(bidx) = parse_gg_showdown(l) {
                street_prog.on_showdown(bidx as usize)?;
                current_street = Street::Showdown;
                showdown_board_idx = bidx;
                if bidx >= 1 {
                    is_rit = true;
                }
                continue;
            }
            if let Some((bidx, st, cards)) = parse_gg_street(l) {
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

        // GG Rush & Cash Drop: `Cash Drop to Pot : total $10`
        if let Some(pos) = l.find("Cash Drop to Pot") {
            if let Some(tpos) = l[pos..].find("total ") {
                let after = &l[pos + tpos + "total ".len()..];
                if let Some(drop_u) = parse_leading_units(after) {
                    if drop_u > 0 {
                        cash_drop_seen += drop_u;
                        events.push(RawEvent::simple(
                            0xFF,
                            Street::Preflop,
                            ActionKind::SplashDrop,
                            drop_u,
                        ));
                    }
                }
            }
            continue;
        }

        // `Dealt to <name> [c1 c2]` or `Dealt to <villain> ` (without cards)
        if let Some(rest) = l.strip_prefix("Dealt to ") {
            if let Some(bpos) = rest.rfind(" [") {
                let name = &rest[..bpos];
                let cards_part = &rest[bpos + 1..];
                if let Some(sidx) = find_seat_by_name(&seats, name) {
                    let hc = HoleCards::parse_tokens(cards_part);
                    if !hc.is_empty() {
                        merge_hole_cards(&mut seats[sidx].hole_cards, hc);
                        seat_active[sidx] = true;
                        dealt_with_cards_count += 1;
                        last_dealt_idx = Some(sidx);
                    }
                }
            } else if let Some(sidx) = find_seat_by_name(&seats, rest.trim_end()) {
                seat_active[sidx] = true;
            }
            continue;
        }

        // `Uncalled bet (X) returned to <name>`
        if let Some(rest) = l.strip_prefix("Uncalled bet (") {
            if let Some(close) = rest.find(") returned to ") {
                let amt_str = &rest[..close];
                let who = &rest[close + ") returned to ".len()..];
                if let (Some(amt), Some(sidx)) =
                    (parse_units(amt_str), find_seat_by_name(&seats, who))
                {
                    if phantom_blind_posted[sidx] > 0 && amt <= phantom_blind_posted[sidx] {
                        // Flipout / all-in-ante phantom blind return: cancels out phantom blind post.
                        phantom_blind_posted[sidx] -= amt;
                        continue;
                    }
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
        if let Some((sidx, act)) = split_actor_colon_action(l, &seats) {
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
            // Flip & Go pineapple discard: `Hero: discards [2c]`
            if let Some(rest) = act_trim.strip_prefix("discards ") {
                let discarded = parse_bracket_cards(rest);
                if !discarded.is_empty() && !seats[sidx].hole_cards.is_empty() {
                    let kept: Vec<Card> = seats[sidx]
                        .hole_cards
                        .as_slice()
                        .iter()
                        .copied()
                        .filter(|c| !discarded.contains(c))
                        .collect();
                    seats[sidx].hole_cards = HoleCards::from_slice(&kept);
                }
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
                    let ai = has_allin_tag(rest) || rem_stacks[sidx] == 0;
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
            if let Some(rest) = act_trim.strip_prefix("posts auto-allin ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    had_allin = true;
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    events.push(RawEvent {
                        actor_seat: seat_no,
                        street: Street::Preflop,
                        action: ActionKind::PostAutoAllin,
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
            if let Some(rest) = act_trim.strip_prefix("posts small blind ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    if amt <= 0 {
                        continue;
                    }
                    if rem_stacks[sidx] == 0 {
                        // GG Flipout prints a phantom SB post after a player already went all-in on ante,
                        // followed by an equal `Uncalled bet (amt) returned`.
                        phantom_blind_posted[sidx] += amt;
                        continue;
                    }
                    let is_second_seat_dead_sb =
                        live_sb_seat.is_some_and(|prev| prev != seat_no);
                    if !is_second_seat_dead_sb {
                        live_sb_seat.get_or_insert(seat_no);
                    }
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    if !is_second_seat_dead_sb {
                        street_put[sidx] += add;
                    }
                    total_put[sidx] += add;
                    let ai = has_allin_tag(rest) || rem_stacks[sidx] == 0;
                    if ai {
                        had_allin = true;
                    }
                    events.push(RawEvent {
                        actor_seat: seat_no,
                        street: Street::Preflop,
                        action: if is_second_seat_dead_sb {
                            ActionKind::PostDead
                        } else {
                            ActionKind::PostSb
                        },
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
                .or_else(|| act_trim.strip_prefix("posts button blind "))
                .or_else(|| act_trim.strip_prefix("posts the button blind "))
            {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    if amt <= 0 {
                        continue;
                    }
                    if rem_stacks[sidx] == 0 {
                        // GG Flipout phantom BB post after all-in ante; cancelled by matching Uncalled bet.
                        phantom_blind_posted[sidx] += amt;
                        continue;
                    }
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    let ai = has_allin_tag(rest) || rem_stacks[sidx] == 0;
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
            if let Some(rest) = act_trim.strip_prefix("posts missed blind ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    let ai_tag = has_allin_tag(rest);
                    // On GGPoker, `posts missed blind $5` (amt < bb_units) is a 100% DEAD missed SB
                    // that does NOT count toward `street_put` on subsequent raises!
                    // Only `amt >= bb_units` carries a live BB (`bb_units`) + dead portion (`amt - bb_units`).
                    let (live, dead) = if amt >= bb_units {
                        (bb_units, amt - bb_units)
                    } else {
                        (0, amt)
                    };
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
            if let Some(rest) = act_trim.strip_prefix("posts small & big blinds ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    let ai_tag = has_allin_tag(rest);
                    let live = bb_units.min(amt);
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
            if let Some(rest) = act_trim.strip_prefix("posts dead blind ") {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    if amt > 0 {
                        let add = amt.min(rem_stacks[sidx]);
                        rem_stacks[sidx] -= add;
                        total_put[sidx] += add;
                        let ai = has_allin_tag(rest) || rem_stacks[sidx] == 0;
                        if ai {
                            had_allin = true;
                        }
                        let mut ev = RawEvent::simple(seat_no, Street::Preflop, ActionKind::PostDead, amt);
                        ev.is_allin_marked = ai;
                        events.push(ev);
                    }
                }
                continue;
            }
            if let Some((rest, is_explicit_posts)) = act_trim
                .strip_prefix("posts straddle ")
                .map(|r| (r, true))
                .or_else(|| act_trim.strip_prefix("straddle ").map(|r| (r, false)))
            {
                if let Some(amt) = parse_leading_units(rest) {
                    seat_active[sidx] = true;
                    let desired_add = if !is_explicit_posts && street_put[sidx] > 0 {
                        (amt - street_put[sidx]).max(0)
                    } else {
                        amt
                    };
                    let add = desired_add.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    straddle_units = straddle_units.max(amt);
                    let ai = has_allin_tag(rest) || rem_stacks[sidx] == 0;
                    if ai {
                        had_allin = true;
                    }
                    let mut ev = RawEvent::simple(
                        seat_no,
                        Street::Preflop,
                        ActionKind::PostStraddle,
                        desired_add,
                    );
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
                    let ai = has_allin_tag(rest) || rem_stacks[sidx] == 0;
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
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    let ai = has_allin_tag(rest) || rem_stacks[sidx] == 0;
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
                        let desired_add = (to_amt - street_put[sidx]).max(0);
                        let add = desired_add.min(rem_stacks[sidx]);
                        rem_stacks[sidx] -= add;
                        street_put[sidx] += add;
                        total_put[sidx] += add;
                        let ai = has_allin_tag(after_to) || rem_stacks[sidx] == 0;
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
                    seat_active[sidx] = true;
                    let add = add_amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    let ai = has_allin_tag(rest) || rem_stacks[sidx] == 0;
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
            // Handles both 2-card show and GG 1-card show (`shows [Ah]`) cleanly!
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
            if let Some(rest) = strip_action_keyword_ws(act_trim, "collected") {
                let (amt, _) = parse_required_collect_amount_and_validate_tail(rest, "collected")?;
                if amt < 0 {
                    return Err(QuarantineReason::ParseError(format!(
                        "GGPoker: negative collected amount `{rest}`"
                    )));
                }
                if amt == 0 {
                    saw_zero_collect = true;
                }
                seat_active[sidx] = true;
                total_collected = total_collected
                    .checked_add(amt)
                    .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
                let is_side_pot = pd_model::pot_layers::contains_side_pot_kw(rest);
                let bidx =
                    parse_collect_board_idx(rest, showdown_board_idx, is_rit, is_side_pot, true)?;
                let bucket = classify_collect_pot_bucket(rest)?;
                record_collect_bucket(&mut collect_buckets, bidx, bucket, amt, sidx)?;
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
                continue;
            }
            // GG Cashout syntax: `Hero: Receives Cashout ($45.20)` or `Hero: Pays Cashout Risk ($45.20)`
            if parse_actor_cashout_line(
                act_trim,
                sidx,
                &mut seat_active,
                &mut cashouts,
            )? {
                continue;
            }
            continue;
        }

        // `<name> collected X from ...` or `<name> cashed out ...`
        if let Some((sidx, tail)) =
            split_actor_space_if(l, &seats, is_group_a_collect_or_cashout_tail)
        {
            let seat_no = seats[sidx].seat_no;
            if let Some(rest) = strip_action_keyword_ws(tail, "collected") {
                let (amt, _) = parse_required_collect_amount_and_validate_tail(rest, "collected")?;
                if amt < 0 {
                    return Err(QuarantineReason::ParseError(format!(
                        "GGPoker: negative collected amount `{rest}`"
                    )));
                }
                if amt == 0 {
                    saw_zero_collect = true;
                }
                seat_active[sidx] = true;
                total_collected = total_collected
                    .checked_add(amt)
                    .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
                let is_side_pot = pd_model::pot_layers::contains_side_pot_kw(rest);
                let bidx = parse_collect_board_idx(rest, showdown_board_idx, is_rit, is_side_pot, true)?;
                let bucket = classify_collect_pot_bucket(rest)?;
                record_collect_bucket(&mut collect_buckets, bidx, bucket, amt, sidx)?;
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
                continue;
            }
            if parse_actor_cashout_line(
                tail,
                sidx,
                &mut seat_active,
                &mut cashouts,
            )? {
                continue;
            }
            continue;
        }
        if let Some(rec) = parse_standalone_cashout_record(l)? {
            cashouts.push(CashoutEntry {
                seat_idx: None,
                payout: rec.payout,
                fee: rec.fee,
                risk: 0,
                has_explicit_fee: rec.has_explicit_fee,
            });
        } else {
            detect_unknown_actor_collect_or_cashout(l, bb_units)?;
        }
    }

    if dealt_with_cards_count == 1 {
        if let Some(sidx) = last_dealt_idx {
            seats[sidx].is_hero = true;
        }
    }

    // Reconcile Cash Drop & Cashout with strict chip conservation
    if !summary_monetary_buf.is_empty() {
        let sp = parse_summary_pot_line_strict(&summary_monetary_buf);
        rake_units = sp.rake;
        splash_fee_units = sp.splash_fee;
        jackpot_units = sp.jackpot;
        summary_pot = sp;
    }
    let sum_put_in_i: i128 = total_put.iter().map(|&v| v as i128).sum();
    let fees_i: i128 =
        (rake_units as i128) + (splash_fee_units as i128) + (jackpot_units as i128);
    if sum_put_in_i < 0
        || sum_put_in_i > i64::MAX as i128
        || fees_i < 0
        || fees_i > i64::MAX as i128
    {
        return Err(QuarantineReason::ParseError("monetary sum overflow".to_string()));
    }
    let base_net_pot_i = sum_put_in_i - (total_returned as i128);
    let pot_after_fees_i = base_net_pot_i - fees_i;
    let base_net_pot: Units = base_net_pot_i.clamp(i64::MIN as i128, i64::MAX as i128) as Units;

    let mut splash_dropped_units: Units = 0;
    if cash_drop_seen > 0 {
        let diff_without = (pot_after_fees_i - (total_collected as i128)).abs();
        let diff_with =
            (pot_after_fees_i + (cash_drop_seen as i128) - (total_collected as i128)).abs();
        if diff_with < diff_without {
            splash_dropped_units = cash_drop_seen;
        }
    }

    if saw_zero_collect && cashouts.is_empty() {
        return Err(QuarantineReason::ParseError(
            "GGPoker: zero collected amount without cashout".to_string(),
        ));
    }

    let max_hole = seats.iter().map(|s| s.hole_cards.len).max().unwrap_or(0);
    if game_type == GameType::Plo4 {
        if max_hole == 5 {
            game_type = GameType::Plo5;
        } else if max_hole == 6 {
            game_type = GameType::Plo6;
        }
    }
    let is_multi_board = is_rit || boards.lens[1] > 0;
    let nlh_ctx = pd_model::pot_layers::compute_nlh_showdown_context(
        game_type,
        &seats,
        &boards,
        is_multi_board,
    );
    let ranks_for_co = pd_model::pot_layers::compute_showdown_ranks_for_cashout(
        game_type,
        &seats,
        &boards,
        is_multi_board,
        nlh_ctx.as_ref(),
    );
    let (exact_layers, collected_by_seat) =
        build_exact_layers_and_collected(&seats, &events, &total_put)?;
    let (all_layers_covered, winner_cashed_out_pot_i, non_winner_co_payout_i, non_winner_co_fee_i) =
        evaluate_cashout_pot_layers(
            &exact_layers,
            &collected_by_seat,
            &seat_collects,
            &seats,
            &cashouts,
            ranks_for_co.as_deref(),
            is_rit,
            boards.lens[1] > 0,
            splash_dropped_units,
            bb_units,
        )?;

    let total_pot_reported = summary_pot
        .total_pot
        .as_ref()
        .and_then(|r| r.as_ref().ok().copied());
    let cashout_fee_units = reconcile_executed_cashouts(
        &seats,
        &mut events,
        &cashouts,
        had_allin,
        total_collected as i128,
        pot_after_fees_i,
        splash_dropped_units,
        base_net_pot_i,
        total_pot_reported,
        bb_units,
        saw_zero_collect,
        all_layers_covered,
        winner_cashed_out_pot_i,
        non_winner_co_payout_i,
        non_winner_co_fee_i,
    )?;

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
    let format = match id_prefix {
        "RC" => GameFormat::SnapZoom,
        "SG" => GameFormat::BlastSpin,
        "AF" => {
            if is_tournament {
                detect_tournament_format_canonical(
                    Room::GGPoker,
                    title,
                    "AF",
                    has_bounty,
                    bounty_pool_cents,
                )
            } else {
                GameFormat::AllInOrFold
            }
        }
        "BR" => GameFormat::BattleRoyale,
        "MB" => GameFormat::MysteryBounty,
        "HD" | "OM" | "SD" => GameFormat::Cash,
        _ => {
            if is_tournament {
                detect_tournament_format_canonical(
                    Room::GGPoker,
                    title,
                    id_prefix,
                    has_bounty,
                    bounty_pool_cents,
                )
            } else if table_name.starts_with("AF") {
                GameFormat::AllInOrFold
            } else if table_name.starts_with("RC") {
                GameFormat::SnapZoom
            } else {
                GameFormat::Cash
            }
        }
    };

    if !crate::group_a::ps_common::is_converted_room_table(&table_name) {
        if let Some(err_msg) = summary_pot.first_error() {
            return Err(pd_model::QuarantineReason::ParseError(err_msg));
        }
    }

    if cashouts.is_empty()
        && cashout_fee_units == 0
        && !crate::group_a::ps_common::is_converted_room_table(&table_name)
    {
        validate_reported_pot_and_buckets_with_showdown(
            &summary_pot,
            &exact_layers,
            &collected_by_seat,
            base_net_pot,
            rake_units,
            splash_fee_units,
            jackpot_units,
            splash_dropped_units,
            is_rit,
            boards.lens[1] > 0,
            format.chip_tolerance(bb_units),
            currency == Currency::Chips,
            bb_units,
            &collect_buckets,
            &seat_collects,
            nlh_ctx.as_ref().map(|c| c.ranks.as_slice()),
            nlh_ctx.as_ref(),
            true,
        )?;
    }

    Ok(RawParsedHand {
        room: Room::GGPoker,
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
        splash_dropped_units,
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

fn find_gg_stakes_parens(rest: &str) -> Option<(Units, Units, Units, &str)> {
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
    // Pass 2: GG Short Deck button-blind/ante formats:
    // - `ShortDeck No Limit - Level14(1,000)` or `6+ Hold'em No Limit ($2)`
    // - `ShortDeck No Limit ($0.05($0.05))` (nested parens: outer=ante, inner=button blind)
    let mut scan2 = rest;
    let is_sd = detect_game_type(rest) == GameType::ShortDeck;
    while let Some(open) = scan2.find('(') {
        let after_open = &scan2[open + 1..];
        let mut depth = 1usize;
        let mut close_opt = None;
        for (i, ch) in after_open.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close_opt = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close) = close_opt else {
            break;
        };
        let inside = after_open[..close].trim();
        let before = &scan2[..open];
        let is_level_or_sd = before.contains("Level") || is_sd;
        if is_level_or_sd && !inside.is_empty() && !inside.contains('/') {
            if let Some(inner_open) = inside.find('(') {
                let outer = inside[..inner_open].trim();
                let inner = inside[inner_open + 1..].trim().trim_end_matches(')').trim();
                if let (Some(ante_u), Some(bb_u)) = (parse_units(outer), parse_units(inner)) {
                    if ante_u > 0 && bb_u > 0 {
                        return Some((0, bb_u, ante_u, inside));
                    }
                }
            } else if let Some(u) = parse_units(inside) {
                if u > 0 {
                    return Some((0, u, u, inside));
                }
            }
        }
        scan2 = &after_open[close + 1..];
    }
    None
}

fn parse_gg_showdown(line: &str) -> Option<u8> {
    match line.trim() {
        "*** SHOWDOWN ***" | "*** SHOW DOWN ***" | "*** FIRST SHOWDOWN ***" | "*** FIRST SHOW DOWN ***" => Some(0),
        "*** SECOND SHOWDOWN ***" | "*** SECOND SHOW DOWN ***" => Some(1),
        "*** THIRD SHOWDOWN ***" | "*** THIRD SHOW DOWN ***" => Some(2),
        _ => None,
    }
}

fn parse_gg_street(line: &str) -> Option<(usize, Street, Vec<Card>)> {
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

fn parse_gg_summary_board(line: &str) -> Option<(usize, Vec<Card>)> {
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

fn parse_gg_summary_seat(line: &str, seats: &[RawSeat]) -> Option<(usize, HoleCards, bool, bool)> {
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

#[inline]
fn has_allin_tag(s: &str) -> bool {
    crate::group_a::ps_common::contains_ascii_ci(s, b"all-in")
        || crate::group_a::ps_common::contains_ascii_ci(s, b"allin")
}
