use crate::binary::{EventV2Rec, HandRec, PlayerHandRec};
use crate::card::{Card, NO_CARD};
use crate::event::{ev_flags, ActionKind, Street};
use crate::hand::{hand_flags, pf_flags, HandAccounting, Position, QuarantineReason, RawParsedHand};
use crate::room::{compute_hand_dedup_key, GameFormat, GameType, Room, Units};

/// Fully verified and enriched canonical hand ready for storage and EV calculation.
#[derive(Clone, Debug)]
pub struct CanonicalHand {
    pub hand_rec: HandRec,
    pub events: Vec<EventV2Rec>,
    pub players: Vec<CanonicalPlayer>,
    pub accounting: HandAccounting,
    pub room_hand_id: String,
    pub tournament_id: Option<String>,
    pub table_name: String,
    pub raw_text: String,
}

#[derive(Clone, Debug)]
pub struct CanonicalPlayer {
    pub player_name: String,
    pub rec: PlayerHandRec,
    pub total_put_in: Units,
    pub total_returned: Units,
    pub total_collected: Units,
    pub folded_street: Option<Street>,
    pub is_allin: bool,
    pub allin_street: Option<Street>,
}

/// Assign canonical positions (`BTN/SB/BB/UTG/...`) to active seats clockwise after `button_seat`.
/// Returns `(positions_by_seat_idx, seat_extra_flags, is_hu_table, has_dead_sb)`.
fn assign_positions(raw: &RawParsedHand) -> (Vec<Position>, Vec<u64>, bool, bool) {
    let n = raw.seats.len();
    let mut positions = vec![Position::Unknown; n];
    let mut extra = vec![0u64; n];
    if n < 2 {
        return (positions, extra, false, false);
    }

    // Sort active seat indices clockwise by physical seat_no
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| raw.seats[i].seat_no);

    // Find button index in sorted clockwise order.
    // If button_seat is exact match, use it; otherwise find seat right before SB poster,
    // or right before BB poster when button_seat is missing (0), or highest seat <= button_seat.
    let btn_ord = order
        .iter()
        .position(|&i| raw.seats[i].seat_no == raw.button_seat)
        .or_else(|| {
            // Infer from SB poster
            let sb_seat = raw
                .events
                .iter()
                .find(|e| e.action == ActionKind::PostSb)
                .map(|e| e.actor_seat);
            if let Some(sb_no) = sb_seat {
                if let Some(sb_pos) = order.iter().position(|&i| raw.seats[i].seat_no == sb_no) {
                    return if n == 2 {
                        Some(sb_pos)
                    } else {
                        Some((sb_pos + n - 1) % n)
                    };
                }
            }
            if raw.button_seat == 0 {
                let bb_seat = raw
                    .events
                    .iter()
                    .find(|e| e.action == ActionKind::PostBb)
                    .map(|e| e.actor_seat);
                if let Some(bb_no) = bb_seat {
                    if let Some(bb_pos) = order.iter().position(|&i| raw.seats[i].seat_no == bb_no)
                    {
                        return Some((bb_pos + n - 1) % n);
                    }
                }
            }
            order
                .iter()
                .rposition(|&i| raw.seats[i].seat_no <= raw.button_seat)
                .or(Some(n - 1))
        })
        .unwrap_or(0);

    let is_hu = n == 2;
    let has_sb_post = raw.events.iter().any(|e| e.action == ActionKind::PostSb);

    if is_hu {
        let btn_idx = order[btn_ord];
        let other_idx = order[(btn_ord + 1) % 2];
        let bb_posted_by_btn = raw
            .events
            .iter()
            .any(|e| e.action == ActionKind::PostBb && e.actor_seat == raw.seats[btn_idx].seat_no);
        if raw.game_type == GameType::ShortDeck && bb_posted_by_btn && !has_sb_post {
            positions[btn_idx] = Position::Btn;
            positions[other_idx] = Position::Co;
            extra[btn_idx] |= pf_flags::HU_TABLE | pf_flags::BB_ON_BTN;
            extra[other_idx] |= pf_flags::HU_TABLE;
            return (positions, extra, true, false);
        }
        positions[btn_idx] = Position::Btn;
        positions[other_idx] = Position::Bb;
        extra[btn_idx] |= pf_flags::HU_TABLE | pf_flags::SB_ON_BTN;
        extra[other_idx] |= pf_flags::HU_TABLE;
        // Detect rare BB-on-BTN in HU (e.g. 888)
        if bb_posted_by_btn {
            extra[btn_idx] |= pf_flags::BB_ON_BTN;
            extra[btn_idx] &= !pf_flags::SB_ON_BTN;
        }
        return (positions, extra, true, false);
    }

    // Standard 3..10-max clockwise order starting AT button:
    // rel=0 -> BTN, then clockwise around the table.
    // Map remaining non-blind seats from CO backwards!
    let mut ring: Vec<usize> = Vec::with_capacity(n);
    for k in 0..n {
        ring.push(order[(btn_ord + k) % n]);
    }

    // Check who actually posted BB and SB in the clockwise ring.
    // Never assume `!has_sb_post` means ring[1] == BB: e.g. ClubGG Level (0/BB) has a live SB
    // seated at ring[1] with 0 posted SB while ring[2] posts BB (so ring[1]=SB, ring[2]=BB!).
    // Conversely, in 3+-max SB-on-BTN (ring[0] posts SB, ring[1] posts BB), there is NO separate
    // SB seat between BTN and BB, so ring[1]=BB and ring[2..]=UTG..CO!
    let bb_ring_pos = raw
        .events
        .iter()
        .find(|e| e.action == ActionKind::PostBb)
        .and_then(|e| ring.iter().position(|&idx| raw.seats[idx].seat_no == e.actor_seat));

    let sb_posted_by_btn = raw
        .events
        .iter()
        .any(|e| e.action == ActionKind::PostSb && e.actor_seat == raw.seats[ring[0]].seat_no);

    let btn_posted_bb = raw
        .events
        .iter()
        .any(|e| e.action == ActionKind::PostBb && e.actor_seat == raw.seats[ring[0]].seat_no);

    if raw.game_type == GameType::ShortDeck && btn_posted_bb && !has_sb_post {
        // Short Deck (6+) button-blind format: BTN posts the live button blind and acts last,
        // remaining seats are UTG..CO with zero SB/BB positions.
        positions[ring[0]] = Position::Btn;
        extra[ring[0]] |= pf_flags::BB_ON_BTN;
        assign_non_blind_positions(&ring[1..], &mut positions);
        return (positions, extra, false, false);
    }

    let two_slot_blinds = bb_ring_pos == Some(1) && (!has_sb_post || sb_posted_by_btn);

    if two_slot_blinds {
        // ring[0] = BTN (or BTN+SB), ring[1] = BB, ring[2..n] = UTG..CO
        positions[ring[0]] = Position::Btn;
        positions[ring[1]] = Position::Bb;
        let rem = &ring[2..];
        assign_non_blind_positions(rem, &mut positions);
        for &idx in &ring {
            extra[idx] |= pf_flags::DEAD_SB_HAND;
        }
    } else {
        // ring[0] = BTN, ring[1] = SB (even if SB=0 / missing PostSb), ring[2] = BB, ring[3..n] = UTG..CO
        positions[ring[0]] = Position::Btn;
        positions[ring[1]] = Position::Sb;
        positions[ring[2]] = Position::Bb;
        let rem = &ring[3..];
        assign_non_blind_positions(rem, &mut positions);
    }

    // Detect rare 888 / ClubGG sb_on_btn on 3+ handed tables
    if sb_posted_by_btn {
        extra[ring[0]] |= pf_flags::SB_ON_BTN;
    }

    (positions, extra, false, two_slot_blinds)
}

fn assign_non_blind_positions(rem: &[usize], positions: &mut [Position]) {
    // `rem` is ordered from earliest to act preflop (UTG) to latest (CO).
    let m = rem.len();
    // Standard suffix mapping from CO backwards: CO, HJ, LJ, UTG2, UTG1, UTG...
    match m {
        0 => {}
        1 => positions[rem[0]] = Position::Co,
        2 => {
            positions[rem[0]] = Position::Hj;
            positions[rem[1]] = Position::Co;
        }
        3 => {
            positions[rem[0]] = Position::Lj;
            positions[rem[1]] = Position::Hj;
            positions[rem[2]] = Position::Co;
        }
        4 => {
            positions[rem[0]] = Position::Utg;
            positions[rem[1]] = Position::Lj;
            positions[rem[2]] = Position::Hj;
            positions[rem[3]] = Position::Co;
        }
        5 => {
            positions[rem[0]] = Position::Utg;
            positions[rem[1]] = Position::Utg1;
            positions[rem[2]] = Position::Lj;
            positions[rem[3]] = Position::Hj;
            positions[rem[4]] = Position::Co;
        }
        6 => {
            positions[rem[0]] = Position::Utg;
            positions[rem[1]] = Position::Utg1;
            positions[rem[2]] = Position::Utg2;
            positions[rem[3]] = Position::Lj;
            positions[rem[4]] = Position::Hj;
            positions[rem[5]] = Position::Co;
        }
        _ => {
            // 10+ max: earliest seats get EP, last 6 get EP1(Utg), EP2(Utg1), MP(Utg2), LJ, HJ, CO
            for (k, &idx) in rem.iter().enumerate() {
                let from_end = m - 1 - k;
                positions[idx] = match from_end {
                    0 => Position::Co,
                    1 => Position::Hj,
                    2 => Position::Lj,
                    3 => Position::Utg2,
                    4 => Position::Utg1,
                    5 => Position::Utg,
                    _ => Position::Ep,
                };
            }
        }
    }
}

/// Central canonicalization, EventV2 enrichment, and strict chip-accounting validator.
/// Guarantees identical poker rules across ALL 10+ room parsers and ZERO silent drops.
pub fn canonicalize_and_verify(
    mut raw: RawParsedHand,
    hand_uid: u64,
    upload_id: u32,
) -> Result<CanonicalHand, QuarantineReason> {
    if raw.bb_units <= 0 {
        return Err(QuarantineReason::InvalidBigBlind);
    }
    if raw.seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    // Validate board lengths and duplicate dealt cards across hole cards and all boards
    let num_boards = (raw.boards.num_boards as usize).clamp(1, 3);
    for b in 0..num_boards {
        let len = raw.boards.lens[b];
        if !matches!(len, 0 | 3 | 4 | 5) {
            return Err(QuarantineReason::ParseError(format!(
                "invalid board #{b} card count {len}"
            )));
        }
    }

    let mut hole_seen = [false; 52];
    for s in &raw.seats {
        for &c in s.hole_cards.as_slice() {
            if c.is_valid() {
                if hole_seen[c.0 as usize] {
                    return Err(QuarantineReason::DuplicateCard(c.to_string()));
                }
                hole_seen[c.0 as usize] = true;
            }
        }
    }
    if raw.is_two_boards {
        let mut two_board_seen = hole_seen;
        for b in 0..num_boards {
            for &c in raw.boards.board(b) {
                if c.is_valid() {
                    if two_board_seen[c.0 as usize] {
                        return Err(QuarantineReason::DuplicateCard(c.to_string()));
                    }
                    two_board_seen[c.0 as usize] = true;
                }
            }
        }
    } else {
        for b in 0..num_boards {
            let mut board_seen = hole_seen;
            for &c in raw.boards.board(b) {
                if c.is_valid() {
                    if board_seen[c.0 as usize] {
                        return Err(QuarantineReason::DuplicateCard(c.to_string()));
                    }
                    board_seen[c.0 as usize] = true;
                }
            }
        }
        for b1 in 0..num_boards {
            let s1 = raw.boards.board(b1);
            for b2 in (b1 + 1)..num_boards {
                let s2 = raw.boards.board(b2);
                let shared_prefix = s1
                    .iter()
                    .zip(s2.iter())
                    .take_while(|(ca, cb)| ca.is_valid() && ca == cb)
                    .count()
                    .min(4);
                for &c1 in &s1[shared_prefix..] {
                    if c1.is_valid() && s2.iter().any(|&c2| c2 == c1) {
                        return Err(QuarantineReason::DuplicateCard(c1.to_string()));
                    }
                }
                for &c2 in &s2[shared_prefix..] {
                    if c2.is_valid() && s1.iter().any(|&c1| c1 == c2) {
                        return Err(QuarantineReason::DuplicateCard(c2.to_string()));
                    }
                }
            }
        }
    }

    raw.seats.sort_by_key(|s| s.seat_no);
    let n = raw.seats.len();
    let mut seat_no_to_idx = [0xFFu8; 32];
    for (idx, s) in raw.seats.iter().enumerate() {
        let sno = s.seat_no as usize;
        if sno >= seat_no_to_idx.len() {
            return Err(QuarantineReason::ParseError(format!(
                "seat number out of range: {}",
                s.seat_no
            )));
        }
        if seat_no_to_idx[sno] != 0xFF {
            return Err(QuarantineReason::ParseError(format!(
                "duplicate seat number {}",
                s.seat_no
            )));
        }
        seat_no_to_idx[sno] = idx as u8;
    }
    let (positions, pos_extra_flags, is_hu_table, has_dead_sb) = assign_positions(&raw);

    // Postflop clockwise acting order (first after BTN -> BTN last)
    let mut postflop_order: Vec<usize> = (0..n).collect();
    postflop_order.sort_by_key(|&i| raw.seats[i].seat_no);
    let btn_ord = postflop_order
        .iter()
        .position(|&i| positions[i] == Position::Btn)
        .unwrap_or(0);
    let mut pf_rank = vec![0usize; n];
    for k in 0..n {
        let idx = postflop_order[(btn_ord + 1 + k) % n];
        pf_rank[idx] = k;
    }

    // Track dynamic state across the hand
    let mut stacks: Vec<Units> = raw.seats.iter().map(|s| s.starting_stack.max(0)).collect();
    let mut invested_total: Vec<Units> = vec![0; n];
    let mut ante_in: Vec<Units> = vec![0; n];
    let mut dead_blind_in: Vec<Units> = vec![0; n];
    let mut invested_street: Vec<Units> = vec![0; n];
    let mut returned_total: Vec<Units> = vec![0; n];
    let mut collected_total: Vec<Units> = vec![0; n];
    let mut folded: Vec<bool> = vec![false; n];
    let mut folded_street: Vec<Option<Street>> = vec![None; n];
    let mut is_allin_seat: Vec<bool> = vec![false; n];
    let mut allin_on_post: Vec<bool> = vec![false; n];
    let mut allin_street: Vec<Option<Street>> = vec![None; n];
    let mut participated: Vec<bool> = vec![false; n];
    let mut sitting_out: Vec<bool> = raw.seats.iter().map(|s| s.is_sitting_out).collect();
    let mut gross_river_bet: Vec<Units> = vec![0; n];
    let mut max_gross_river_bet: Units = 0;
    let is_cap_table = raw.raw_text.contains("reached the")
        || raw
            .table_name
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w.eq_ignore_ascii_case("cap"));
    let mut vpiped: Vec<bool> = vec![false; n];
    let mut pf_bits: Vec<u64> = pos_extra_flags;
    let mut action_count_street: Vec<u8> = vec![0; n];
    let mut acted_at_bet: Vec<Option<Units>> = vec![None; n];
    let mut street_decisions: [u32; 4] = [0; 4];
    let mut street_live_with_chips: [Option<usize>; 4] = [None; 4];

    for (i, s) in raw.seats.iter().enumerate() {
        if !s.hole_cards.is_empty() {
            pf_bits[i] |= pf_flags::HAS_HOLE_CARDS;
        }
        if s.is_hero {
            pf_bits[i] |= pf_flags::IS_HERO;
        }
    }

    let mut current_street = Street::Preflop;
    let mut seen_showdown = false;
    let mut pot: Units = raw.splash_dropped_units;
    let mut street_initial_pot: Units = raw.splash_dropped_units;
    let mut preflop_voluntary_started = false;
    let mut current_bet: Units = 0;
    let mut last_full_raise_inc: Units = raw.bb_units;
    let mut aggressor_seat: u8 = 0xFF;
    let mut pfa_seat: u8 = 0xFF;
    let mut preflop_raise_count: u8 = 0;
    let mut preflop_limp_seen = false;
    let mut flop_full_bet_count: u8 = 0;
    let mut flop_first_bettor: u8 = 0xFF;
    let mut any_timings = false;
    let mut street_last_aggr_ev_idx: [Option<usize>; 4] = [None; 4];

    let h2n_allin_threshold = (raw.bb_units * 3) / 2; // 1.5 bb exact integer
    let chip_tolerance = raw.format.chip_tolerance(raw.bb_units);

    let mut out_events: Vec<EventV2Rec> = Vec::with_capacity(raw.events.len());

    for ev in &raw.events {
        if ev.time_ms > 0 {
            any_timings = true;
        }

        if ev.street == Street::Showdown
            && !matches!(ev.action, ActionKind::Show | ActionKind::Muck)
        {
            seen_showdown = true;
        }

        // Strict street transition validation (prevents out-of-order streets like TURN before FLOP)
        if ev.street.is_betting_street() && !matches!(ev.action, ActionKind::Show | ActionKind::Muck) {
            if seen_showdown {
                return Err(QuarantineReason::InvalidAction(format!(
                    "betting street {:?} event after showdown",
                    ev.street
                )));
            }
            if (ev.street as u8) < (current_street as u8) {
                return Err(QuarantineReason::InvalidAction(format!(
                    "out-of-order street {:?} after {:?}",
                    ev.street, current_street
                )));
            }
        }

        // Street transition resets street bets & action counters
        if ev.street.is_betting_street()
            && !matches!(ev.action, ActionKind::Show | ActionKind::Muck)
            && ev.street != current_street
        {
            let req_board_len = match ev.street {
                Street::Flop => 3u8,
                Street::Turn => 4u8,
                Street::River => 5u8,
                _ => 0u8,
            };
            let b_len = raw.boards.lens[(ev.board_idx as usize).min(2)].max(raw.boards.lens[0]);
            if req_board_len > 0 && b_len < req_board_len {
                return Err(QuarantineReason::InvalidAction(format!(
                    "missing board cards for {:?} (board len={b_len})",
                    ev.street
                )));
            }
            let prev_st = current_street as usize;
            let next_st = ev.street as usize;
            if next_st > prev_st && next_st < 4 {
                let live_now = (0..n)
                    .filter(|&i| {
                        participated[i]
                            && !sitting_out[i]
                            && !folded[i]
                            && !is_allin_seat[i]
                            && stacks[i] > 0
                    })
                    .count();
                for s in (prev_st + 1)..=next_st {
                    if street_live_with_chips[s].is_none() {
                        street_live_with_chips[s] = Some(live_now);
                    }
                }
            }
            current_street = ev.street;
            street_initial_pot = pot;
            current_bet = 0;
            last_full_raise_inc = raw.bb_units;
            aggressor_seat = 0xFF;
            invested_street.fill(0);
            action_count_street.fill(0);
            acted_at_bet.fill(None);

            // Mark SawFlop / SawTurn / SawRiver for non-folded players
            let saw_bit = match current_street {
                Street::Flop => pf_flags::SAW_FLOP,
                Street::Turn => pf_flags::SAW_TURN,
                Street::River => pf_flags::SAW_RIVER,
                _ => 0,
            };
            if saw_bit != 0 {
                for i in 0..n {
                    if !folded[i] && !sitting_out[i] {
                        pf_bits[i] |= saw_bit;
                    }
                }
            }
        }

        // Observer / splash events without a seated actor
        let idx_opt = if (ev.actor_seat as usize) < seat_no_to_idx.len() {
            let v = seat_no_to_idx[ev.actor_seat as usize];
            if v == 0xFF { None } else { Some(v as usize) }
        } else {
            None
        };

        let Some(idx) = idx_opt else {
            // Preserve meta/observer/splash events with actor_seat=0xFF
            if matches!(
                ev.action,
                ActionKind::SplashDrop
                    | ActionKind::ObserverEnter
                    | ActionKind::ObserverSitDown
                    | ActionKind::ObserverBuyin
            ) {
                out_events.push(EventV2Rec {
                    actor_seat: 0xFF,
                    street: ev.street as u8,
                    action: ev.action as u8,
                    action_num_on_street: 0,
                    active_players_with_chips: 0,
                    players_in_pot: 0,
                    aggressor_seat: 0xFF,
                    board_idx: ev.board_idx,
                    flags: 0,
                    time_ms: ev.time_ms,
                    amount: ev.amount,
                    total_street_bet: 0,
                    effective_amount: ev.amount,
                    pot_before: pot,
                    street_initial_pot,
                    prev_bet_increment: 0,
                    own_stack_before: 0,
                    eff_stack_at_decision: 0,
                    eff_stack_vpiped: 0,
                    actor_invested_before: 0,
                });
            }
            continue;
        };

        if current_street == Street::Preflop
            && !preflop_voluntary_started
            && ev.action.is_decision()
        {
            street_initial_pot = pot;
            preflop_voluntary_started = true;
        }

        let own_stack_before = stacks[idx];
        let actor_invested_before = invested_total[idx];
        let pot_before = pot;

        // Compute live player counts and 4 stack definitions strictly BEFORE action (zero lookahead!)
        // Treat capped / marked-all-in seats as having 0 playable chips behind so Cap tables never
        // corrupt effective stacks, IP/OOP geometry, or raise availability.
        let mut players_in_pot = 0u8;
        let mut active_with_chips = 0u8;
        let mut max_other_effective_total: Units = 0;
        let mut max_vpiped_other: Units = 0;
        let mut has_vpiped_other = false;

        // Actor's total available behind + already committed on street
        let actor_total_available = own_stack_before + invested_street[idx];
        for j in 0..n {
            if !folded[j] && !sitting_out[j] {
                players_in_pot += 1;
                let rem_j = if is_allin_seat[j] { 0 } else { stacks[j] };
                if rem_j > 0 {
                    active_with_chips += 1;
                }
                if j != idx {
                    let other_avail = rem_j + invested_street[j];
                    if other_avail > max_other_effective_total {
                        max_other_effective_total = other_avail;
                    }
                    if vpiped[j] {
                        has_vpiped_other = true;
                        if other_avail > max_vpiped_other {
                            max_vpiped_other = other_avail;
                        }
                    }
                }
            }
        }
        // Remaining stack-based effective stack at decision = min(own_stack_before, max_other_available_vs_actor_bet)
        let max_other_stack = (0..n)
            .filter(|&j| j != idx && !folded[j] && !sitting_out[j])
            .map(|j| {
                let rem_j = if is_allin_seat[j] { 0 } else { stacks[j] };
                (rem_j + invested_street[j] - invested_street[idx]).max(0)
            })
            .max()
            .unwrap_or(0);
        let eff_stack_at_decision = own_stack_before.min(max_other_stack);
        let eff_stack_vpiped = if has_vpiped_other {
            let max_vpip_stack = (0..n)
                .filter(|&j| j != idx && !folded[j] && !sitting_out[j] && vpiped[j])
                .map(|j| {
                    let rem_j = if is_allin_seat[j] { 0 } else { stacks[j] };
                    (rem_j + invested_street[j] - invested_street[idx]).max(0)
                })
                .max()
                .unwrap_or(0);
            own_stack_before.min(max_vpip_stack)
        } else {
            eff_stack_at_decision
        };

        let is_forced_post_allin_fold = ev.action == ActionKind::Fold
            && !ev.synthesized
            && allin_on_post[idx]
            && is_allin_seat[idx]
            && stacks[idx] == 0
            && current_street == Street::Preflop;

        // Compute relative position among live players with chips (plus actor if actor has chips)
        let mut flags: u32 = 0;
        if ev.synthesized || is_forced_post_allin_fold {
            flags |= ev_flags::SYNTHESIZED_FOLD;
        }
        if pfa_seat == idx as u8 {
            flags |= ev_flags::IS_PFA;
        }

        if ev.action.is_decision() {
            sitting_out[idx] = false;
            if folded[idx] {
                return Err(QuarantineReason::InvalidAction(format!(
                    "seat {} acted after folding on {:?}",
                    raw.seats[idx].seat_no, current_street
                )));
            }
            if !ev.synthesized && !is_forced_post_allin_fold && is_allin_seat[idx] && stacks[idx] == 0 {
                return Err(QuarantineReason::InvalidAction(format!(
                    "seat {} made voluntary decision after strict all-in on {:?}",
                    raw.seats[idx].seat_no, current_street
                )));
            }
            if !is_forced_post_allin_fold {
                participated[idx] = true;
                sitting_out[idx] = false;
                if (current_street as usize) < 4 {
                    street_decisions[current_street as usize] += 1;
                }
                let mut live_before = 0usize;
                let mut live_after = 0usize;
                let my_rank = pf_rank[idx];
                for j in 0..n {
                    if j != idx && !folded[j] && !sitting_out[j] && !is_allin_seat[j] && stacks[j] > 0 {
                        if pf_rank[j] < my_rank {
                            live_before += 1;
                        } else {
                            live_after += 1;
                        }
                    }
                }
                if live_after == 0 && live_before > 0 {
                    flags |= ev_flags::IS_IP_ALL | ev_flags::REL_POS_LAST;
                } else if live_before == 0 && live_after > 0 {
                    flags |= ev_flags::IS_OOP_ALL | ev_flags::REL_POS_FIRST;
                } else if live_before > 0 && live_after > 0 {
                    flags |= ev_flags::REL_POS_MIDDLE;
                }

                // Determine legal raise availability BEFORE action
                let to_call = (current_bet - invested_street[idx]).max(0);
                let min_raise_inc = last_full_raise_inc.max(raw.bb_units);
                let min_raise_add = if current_bet == 0 {
                    raw.bb_units
                } else {
                    to_call + min_raise_inc
                };
                let betting_reopened = match acted_at_bet[idx] {
                    None => true,
                    Some(prev_bet) => (current_bet - prev_bet) >= min_raise_inc,
                };
                if betting_reopened && own_stack_before > to_call && max_other_stack > to_call {
                    flags |= ev_flags::RAISE_AVAIL;
                    if own_stack_before > min_raise_add && max_other_stack > min_raise_add {
                        flags |= ev_flags::RAISE_NONALLIN_AVAIL;
                    }
                }
                if aggressor_seat != 0xFF && is_allin_seat[aggressor_seat as usize] {
                    flags |= ev_flags::FACING_ALLIN;
                }

                action_count_street[idx] = action_count_street[idx].saturating_add(1);
                if action_count_street[idx] == 1 {
                    flags |= ev_flags::IS_FIRST_ACTOR_STREET;
                }
            }
        }

        // Compute actual chips added & mutate state
        let mut chips_added: Units = 0;
        let mut effective_amount: Units = 0;
        let mut canonical_action = ev.action;
        let prev_bet_inc_snapshot = last_full_raise_inc;
        let raise_avail = (flags & ev_flags::RAISE_AVAIL) != 0;

        match ev.action {
            ActionKind::PostAnte | ActionKind::PostDead => {
                // Never subtract posts beyond starting stack (fixes PokerLens all-in-on-post bug!)
                chips_added = ev.amount.max(0).min(stacks[idx]);
                stacks[idx] -= chips_added;
                invested_total[idx] += chips_added;
                if ev.action == ActionKind::PostAnte {
                    ante_in[idx] += chips_added;
                } else {
                    dead_blind_in[idx] += chips_added;
                }
                if chips_added > 0 {
                    participated[idx] = true;
                }
                pot += chips_added;
                effective_amount = chips_added;
                if ev.is_allin_marked {
                    flags |= ev_flags::ROOM_ALLIN_MARKED;
                }
                if (stacks[idx] == 0 && chips_added > 0)
                    || (is_cap_table && ev.is_allin_marked)
                {
                    is_allin_seat[idx] = true;
                    allin_on_post[idx] = true;
                    allin_street[idx].get_or_insert(current_street);
                    flags |= ev_flags::STRICT_ALLIN | ev_flags::ALLIN_ON_POST;
                } else if ev.is_allin_marked && stacks[idx] <= h2n_allin_threshold {
                    allin_on_post[idx] = true;
                    flags |= ev_flags::ALLIN_ON_POST | ev_flags::H2N_ALLIN_15BB;
                }
            }
            ActionKind::PostSb | ActionKind::PostBb | ActionKind::PostStraddle | ActionKind::PostAutoAllin => {
                chips_added = ev.amount.max(0).min(stacks[idx]);
                stacks[idx] -= chips_added;
                invested_total[idx] += chips_added;
                invested_street[idx] += chips_added;
                if chips_added > 0 {
                    participated[idx] = true;
                }
                pot += chips_added;
                if invested_street[idx] > current_bet {
                    current_bet = invested_street[idx];
                }
                if current_street == Street::Preflop
                    && ev.action == ActionKind::PostBb
                    && stacks[idx] == 0
                    && invested_street[idx] < raw.bb_units
                    && raw.bb_units > current_bet
                {
                    current_bet = raw.bb_units;
                }
                if ev.action == ActionKind::PostStraddle {
                    pf_bits[idx] |= pf_flags::POSTED_STRADDLE;
                }
                effective_amount = chips_added;
                if ev.is_allin_marked {
                    flags |= ev_flags::ROOM_ALLIN_MARKED;
                }
                if (stacks[idx] == 0 && chips_added > 0)
                    || (ev.action == ActionKind::PostAutoAllin)
                    || (is_cap_table && ev.is_allin_marked)
                {
                    is_allin_seat[idx] = true;
                    allin_on_post[idx] = true;
                    allin_street[idx].get_or_insert(current_street);
                    flags |= ev_flags::STRICT_ALLIN | ev_flags::ALLIN_ON_POST;
                } else if ev.is_allin_marked && stacks[idx] <= h2n_allin_threshold {
                    allin_on_post[idx] = true;
                    flags |= ev_flags::ALLIN_ON_POST | ev_flags::H2N_ALLIN_15BB;
                }
            }
            ActionKind::Fold => {
                // Record preflop/flop opportunity flags BEFORE folding (skip non-voluntary forced post-allin folds)
                if !is_forced_post_allin_fold {
                    record_decision_opportunities(
                        current_street,
                        idx,
                        preflop_raise_count,
                        preflop_limp_seen,
                        pfa_seat,
                        flop_full_bet_count,
                        flop_first_bettor,
                        current_bet,
                        invested_street[idx],
                        raise_avail,
                        ActionKind::Fold,
                        &mut pf_bits,
                    );
                }
                folded[idx] = true;
                folded_street[idx] = Some(current_street);
                if !is_forced_post_allin_fold {
                    acted_at_bet[idx] = Some(current_bet);
                }
                let to_call = (current_bet - invested_street[idx]).max(0);
                effective_amount = if is_forced_post_allin_fold {
                    0
                } else {
                    to_call.min(own_stack_before)
                };
            }
            ActionKind::Check => {
                record_decision_opportunities(
                    current_street,
                    idx,
                    preflop_raise_count,
                    preflop_limp_seen,
                    pfa_seat,
                    flop_full_bet_count,
                    flop_first_bettor,
                    current_bet,
                    invested_street[idx],
                    raise_avail,
                    ActionKind::Check,
                    &mut pf_bits,
                );
                acted_at_bet[idx] = Some(current_bet);
            }
            ActionKind::Call => {
                let to_call = (current_bet - invested_street[idx]).max(0);
                let requested = if ev.amount > 0 { ev.amount } else { to_call };
                chips_added = requested.min(stacks[idx]);
                effective_amount = chips_added;

                record_decision_opportunities(
                    current_street,
                    idx,
                    preflop_raise_count,
                    preflop_limp_seen,
                    pfa_seat,
                    flop_full_bet_count,
                    flop_first_bettor,
                    current_bet,
                    invested_street[idx],
                    raise_avail,
                    ActionKind::Call,
                    &mut pf_bits,
                );

                stacks[idx] -= chips_added;
                invested_total[idx] += chips_added;
                invested_street[idx] += chips_added;
                if invested_street[idx] > current_bet {
                    current_bet = invested_street[idx];
                }
                if current_street == Street::River {
                    gross_river_bet[idx] += chips_added;
                    if gross_river_bet[idx] > max_gross_river_bet {
                        max_gross_river_bet = gross_river_bet[idx];
                    }
                }
                pot += chips_added;
                if current_street == Street::Preflop {
                    vpiped[idx] = true;
                    pf_bits[idx] |= pf_flags::VPIP;
                    if preflop_raise_count == 0 {
                        preflop_limp_seen = true;
                        pf_bits[idx] |= pf_flags::LIMP;
                    }
                }
                acted_at_bet[idx] = Some(current_bet);
                flags |= ev_flags::IS_VOLUNTARY;
                let coinpoker_quirk = raw.room == Room::CoinPoker
                    && ev.is_allin_marked
                    && stacks[idx] <= raw.bb_units.max(100) * 2;
                if ev.is_allin_marked {
                    flags |= ev_flags::ROOM_ALLIN_MARKED;
                    if !is_cap_table && !coinpoker_quirk && stacks[idx] > h2n_allin_threshold {
                        return Err(QuarantineReason::InvalidAction(format!(
                            "corrupted starting stack: seat {} marked all-in on call with {} units remaining (>1.5bb)",
                            raw.seats[idx].seat_no, stacks[idx]
                        )));
                    }
                }
                if stacks[idx] == 0 || (is_cap_table && ev.is_allin_marked) {
                    is_allin_seat[idx] = true;
                    allin_street[idx].get_or_insert(current_street);
                    pf_bits[idx] |= pf_flags::HAD_ALLIN;
                    flags |= ev_flags::STRICT_ALLIN | ev_flags::H2N_ALLIN_15BB;
                } else {
                    if stacks[idx] <= h2n_allin_threshold {
                        flags |= ev_flags::H2N_ALLIN_15BB;
                    }
                    if coinpoker_quirk || (ev.is_allin_marked && stacks[idx] <= chip_tolerance) {
                        is_allin_seat[idx] = true;
                        allin_street[idx].get_or_insert(current_street);
                        pf_bits[idx] |= pf_flags::HAD_ALLIN;
                    }
                }
            }
            ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn => {
                let desired_add = if ev.action == ActionKind::AllIn && ev.amount <= 0 {
                    stacks[idx]
                } else if ev.is_raise_to {
                    (ev.amount - invested_street[idx]).max(0)
                } else {
                    ev.amount.max(0)
                };
                chips_added = desired_add.min(stacks[idx]);
                let new_street_bet = invested_street[idx] + chips_added;

                // Normalize `AllIn` into Call vs Bet vs Raise semantics cleanly
                if ev.action == ActionKind::AllIn {
                    if new_street_bet <= current_bet {
                        canonical_action = ActionKind::Call;
                    } else if current_bet == 0 {
                        canonical_action = ActionKind::Bet;
                    } else {
                        canonical_action = ActionKind::Raise;
                    }
                } else if ev.action == ActionKind::Raise && current_bet == 0 {
                    canonical_action = ActionKind::Bet;
                }

                let is_aggr = new_street_bet > current_bet;
                record_decision_opportunities(
                    current_street,
                    idx,
                    preflop_raise_count,
                    preflop_limp_seen,
                    pfa_seat,
                    flop_full_bet_count,
                    flop_first_bettor,
                    current_bet,
                    invested_street[idx],
                    raise_avail,
                    canonical_action,
                    &mut pf_bits,
                );

                // Effective bet amount capped by maximum opponent total available behind
                let max_other_behind_total = (0..n)
                    .filter(|&j| j != idx && !folded[j] && !sitting_out[j])
                    .map(|j| {
                        let rem_j = if is_allin_seat[j] { 0 } else { stacks[j] };
                        rem_j + invested_street[j]
                    })
                    .max()
                    .unwrap_or(0);
                let eff_new_bet = new_street_bet.min(max_other_behind_total);
                effective_amount = (eff_new_bet - invested_street[idx]).max(0).min(chips_added);

                stacks[idx] -= chips_added;
                invested_total[idx] += chips_added;
                invested_street[idx] = new_street_bet;
                if current_street == Street::River {
                    gross_river_bet[idx] += chips_added;
                    if gross_river_bet[idx] > max_gross_river_bet {
                        max_gross_river_bet = gross_river_bet[idx];
                    }
                }
                pot += chips_added;
                if current_street == Street::Preflop {
                    vpiped[idx] = true;
                    pf_bits[idx] |= pf_flags::VPIP;
                }
                flags |= ev_flags::IS_VOLUNTARY;

                let coinpoker_quirk = raw.room == Room::CoinPoker
                    && ev.is_allin_marked
                    && stacks[idx] <= raw.bb_units.max(100) * 2;
                if ev.is_allin_marked {
                    flags |= ev_flags::ROOM_ALLIN_MARKED;
                    if !is_cap_table && !coinpoker_quirk && stacks[idx] > h2n_allin_threshold {
                        return Err(QuarantineReason::InvalidAction(format!(
                            "corrupted starting stack: seat {} marked all-in on bet/raise with {} units remaining (>1.5bb)",
                            raw.seats[idx].seat_no, stacks[idx]
                        )));
                    }
                }
                let is_strict_ai = stacks[idx] == 0 || (is_cap_table && ev.is_allin_marked);
                if is_strict_ai {
                    is_allin_seat[idx] = true;
                    allin_street[idx].get_or_insert(current_street);
                    pf_bits[idx] |= pf_flags::HAD_ALLIN;
                    flags |= ev_flags::STRICT_ALLIN | ev_flags::H2N_ALLIN_15BB;
                } else {
                    if stacks[idx] <= h2n_allin_threshold {
                        flags |= ev_flags::H2N_ALLIN_15BB;
                    }
                    if coinpoker_quirk || (ev.is_allin_marked && stacks[idx] <= chip_tolerance) {
                        is_allin_seat[idx] = true;
                        allin_street[idx].get_or_insert(current_street);
                        pf_bits[idx] |= pf_flags::HAD_ALLIN;
                    }
                }
                if new_street_bet >= max_other_behind_total && max_other_behind_total > 0 {
                    flags |= ev_flags::EFFECTIVE_ALLIN;
                }

                if is_aggr {
                    let raise_inc = new_street_bet - current_bet;
                    let is_full_raise = (current_bet == 0
                        && (!is_strict_ai || new_street_bet >= raw.bb_units))
                        || (current_bet > 0 && raise_inc >= last_full_raise_inc);
                    if is_full_raise {
                        last_full_raise_inc = raise_inc.max(raw.bb_units);
                    } else if is_strict_ai {
                        flags |= ev_flags::INCOMPLETE_ALLIN;
                    }
                    current_bet = new_street_bet;
                    acted_at_bet[idx] = Some(current_bet);
                    aggressor_seat = idx as u8;
                    flags |= ev_flags::IS_AGGRESSIVE;

                    if current_street == Street::Preflop {
                        pf_bits[idx] |= pf_flags::PFR;
                        if is_full_raise {
                            preflop_raise_count = preflop_raise_count.saturating_add(1);
                            pfa_seat = idx as u8;
                            if preflop_raise_count == 1 && !preflop_limp_seen {
                                pf_bits[idx] |= pf_flags::RFI;
                            } else if preflop_raise_count == 2 {
                                pf_bits[idx] |= pf_flags::THREE_BET;
                            } else if preflop_raise_count == 3 {
                                pf_bits[idx] |= pf_flags::FOUR_BET;
                            }
                        } else if preflop_raise_count == 0 {
                            preflop_limp_seen = true;
                        }
                    } else if current_street == Street::Flop && is_full_raise {
                        flop_full_bet_count = flop_full_bet_count.saturating_add(1);
                        if flop_first_bettor == 0xFF {
                            flop_first_bettor = idx as u8;
                            if pfa_seat == idx as u8 {
                                pf_bits[idx] |= pf_flags::CBET_FLOP;
                            }
                        }
                    }

                    if (current_street as usize) < 4 {
                        street_last_aggr_ev_idx[current_street as usize] = Some(out_events.len());
                    }
                } else {
                    acted_at_bet[idx] = Some(current_bet);
                    // An all-in that only matches the bet is a call: same limp flag as the Call arm.
                    if ev.action == ActionKind::AllIn
                        && current_street == Street::Preflop
                        && preflop_raise_count == 0
                    {
                        preflop_limp_seen = true;
                        pf_bits[idx] |= pf_flags::LIMP;
                    }
                }
            }
            ActionKind::UncalledReturn => {
                let ret = ev.amount.max(0);
                let next_ret = returned_total[idx]
                    .checked_add(ret)
                    .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
                if next_ret > invested_total[idx].saturating_add(chip_tolerance) {
                    return Err(QuarantineReason::InvalidAction(format!(
                        "uncalled return {ret} exceeds seat {} total invested {}",
                        raw.seats[idx].seat_no, invested_total[idx]
                    )));
                }
                returned_total[idx] = next_ret;
                invested_street[idx] = (invested_street[idx] - ret).max(0);
                stacks[idx] = stacks[idx]
                    .checked_add(ret)
                    .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
                pot = (pot - ret).max(0);
                chips_added = ret;
                effective_amount = ret;
            }
            ActionKind::Collect | ActionKind::CashOut => {
                if ev.action == ActionKind::Collect && ev.board_idx > 0 {
                    let has_board_cards = raw
                        .boards
                        .lens
                        .get(ev.board_idx as usize)
                        .copied()
                        .unwrap_or(0)
                        > 0;
                    let valid_board = ev.board_idx < 3
                        && (has_board_cards
                            || (ev.board_idx == 1 && (raw.is_rit || raw.is_two_boards))
                            || (ev.board_idx == 2 && raw.is_rit && raw.boards.num_boards >= 3));
                    if !valid_board {
                        return Err(QuarantineReason::ParseError(format!(
                            "collect event references nonexistent board {}",
                            ev.board_idx + 1
                        )));
                    }
                }
                sitting_out[idx] = false;
                let col = ev.amount.max(0);
                stacks[idx] = stacks[idx]
                    .checked_add(col)
                    .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
                collected_total[idx] = collected_total[idx]
                    .checked_add(col)
                    .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
                if col > 0 {
                    pf_bits[idx] |= pf_flags::WON_ANY_POT;
                    if (pf_bits[idx] & pf_flags::SAW_FLOP) != 0 {
                        pf_bits[idx] |= pf_flags::WWSF_WON;
                    }
                }
                chips_added = col;
                effective_amount = col;
            }
            ActionKind::Show | ActionKind::Muck => {
                sitting_out[idx] = false;
                // Do NOT set WENT_TO_SD here: voluntary shows after uncontested folds and
                // exposed-card exports (ClawPoker, 888 PLO4) emit `shows [...]` even when no
                // showdown happened. True showdown (`reached_sd`) is computed strictly below
                // from `non_folded_count >= 2 && 5-card board`.
            }
            _ => {}
        }

        let _ = actor_total_available; // kept clear above
        out_events.push(EventV2Rec {
            actor_seat: idx as u8,
            street: ev.street as u8,
            action: canonical_action as u8,
            action_num_on_street: action_count_street[idx],
            active_players_with_chips: active_with_chips,
            players_in_pot,
            aggressor_seat,
            board_idx: ev.board_idx,
            flags,
            time_ms: ev.time_ms,
            amount: chips_added,
            total_street_bet: invested_street[idx],
            effective_amount,
            pot_before,
            street_initial_pot,
            prev_bet_increment: prev_bet_inc_snapshot,
            own_stack_before,
            eff_stack_at_decision,
            eff_stack_vpiped,
            actor_invested_before,
        });
    }

    // Back-patch H2N `p4` (`IS_LAST_AGGR_STREET`) for each street's final aggressive event
    for opt_idx in street_last_aggr_ev_idx.into_iter().flatten() {
        out_events[opt_idx].flags |= ev_flags::IS_LAST_AGGR_STREET;
    }

    // Finalize Showdown / BB-walk / Won/Lost at SD flags
    // Require >= 2 active, non-sitting-out, non-folded seats who actually matched the River bet
    // (or are already all-in) so uncontested River bets/shoves + fold can NEVER be flagged as WENT_TO_SD.
    let has_full_board = raw.boards.lens[0] == 5 || raw.boards.lens[1] == 5;
    let mut sd_eligible = vec![false; n];
    let mut sd_eligible_count = 0usize;
    let mut participated_non_folded_count = 0usize;
    for i in 0..n {
        if participated[i] && !sitting_out[i] && !folded[i] {
            participated_non_folded_count += 1;
            let matched_river = max_gross_river_bet == 0
                || gross_river_bet[i] + chip_tolerance >= max_gross_river_bet
                || is_allin_seat[i]
                || stacks[i].saturating_sub(collected_total[i]) <= chip_tolerance;
            if matched_river {
                sd_eligible[i] = true;
                sd_eligible_count += 1;
            }
        }
    }
    let reached_sd = sd_eligible_count >= 2 && has_full_board;
    if reached_sd {
        for i in 0..n {
            if sd_eligible[i] {
                pf_bits[i] |= pf_flags::WENT_TO_SD;
                if collected_total[i] > 0 {
                    pf_bits[i] |= pf_flags::WON_AT_SD;
                } else {
                    pf_bits[i] |= pf_flags::LOST_AT_SD;
                }
            }
        }
    }
    // BB walk: everyone folded preflop to BB without any VPIP or raise
    if participated_non_folded_count == 1
        && current_street == Street::Preflop
        && preflop_raise_count == 0
        && !preflop_limp_seen
    {
        for i in 0..n {
            if participated[i]
                && !sitting_out[i]
                && !folded[i]
                && (positions[i] == Position::Bb || (pf_bits[i] & pf_flags::BB_ON_BTN) != 0)
            {
                pf_bits[i] |= pf_flags::BB_WALK;
            }
        }
    }

    // Universal poker invariant: a dealt postflop street (FLOP/TURN/RIVER) CANNOT finish with ZERO
    // voluntary decisions while >= 2 active, non-folded, non-all-in players still hold chips > 0.
    // Catches corrupted dataminer stacks (e.g. placeholder 2,000,000 stack hiding a real all-in)
    // and missing street headers (`*** FLOP ***` / `*** TURN ***` dropped in raw text) with 0% FP.
    let max_board_len = raw.boards.lens[0]
        .max(raw.boards.lens[1])
        .max(raw.boards.lens[2]);
    let max_dealt_street: usize = if max_board_len >= 5 {
        3
    } else if max_board_len >= 4 {
        2
    } else if max_board_len >= 3 {
        1
    } else {
        0
    };
    if max_dealt_street >= 1 {
        let final_live_with_chips = (0..n)
            .filter(|&i| {
                participated[i]
                    && !sitting_out[i]
                    && !folded[i]
                    && !is_allin_seat[i]
                    && stacks[i].saturating_sub(collected_total[i]) > 0
            })
            .count();
        for s in 1..=max_dealt_street {
            let live_s = street_live_with_chips[s].unwrap_or(final_live_with_chips);
            if street_decisions[s] == 0 && live_s >= 2 {
                let s_name = match s {
                    1 => "FLOP",
                    2 => "TURN",
                    _ => "RIVER",
                };
                return Err(QuarantineReason::InvalidAction(format!(
                    "unacted {s_name} with {live_s} active non-all-in players still holding chips (corrupted stack or missing street/all-in marker)"
                )));
            }
        }
    }

    if raw.rake_units < 0
        || raw.splash_fee_units < 0
        || raw.jackpot_units < 0
        || raw.splash_dropped_units < 0
    {
        return Err(QuarantineReason::InvalidAction(format!(
            "negative fee/splash amount (rake={}, splash_fee={}, jackpot={}, splash_dropped={})",
            raw.rake_units, raw.splash_fee_units, raw.jackpot_units, raw.splash_dropped_units
        )));
    }

    // Strict chip conservation & payout-layer entitlement verification
    let total_put_in_i: i128 = invested_total.iter().map(|&v| v as i128).sum();
    let total_returned_i: i128 = returned_total.iter().map(|&v| v as i128).sum();
    let total_collected_i: i128 = collected_total.iter().map(|&v| v as i128).sum();
    let fees_total_i: i128 = (raw.rake_units as i128)
        + (raw.splash_fee_units as i128)
        + (raw.jackpot_units as i128);
    if total_put_in_i < 0
        || total_returned_i < 0
        || total_collected_i < 0
        || fees_total_i < 0
        || fees_total_i > i64::MAX as i128
        || total_put_in_i > i64::MAX as i128
        || total_returned_i > i64::MAX as i128
        || total_collected_i > i64::MAX as i128
        || (total_put_in_i + (raw.splash_dropped_units.max(0) as i128)) > i64::MAX as i128
    {
        return Err(QuarantineReason::ParseError("monetary sum overflow".to_string()));
    }
    let total_put_in: Units = total_put_in_i as Units;
    let total_returned: Units = total_returned_i as Units;
    let total_collected: Units = total_collected_i as Units;
    let fees_total: Units = fees_total_i as Units;
    let imbalance_i: i128 = total_put_in_i + (raw.splash_dropped_units as i128)
        - total_returned_i
        - total_collected_i
        - fees_total_i
        - (raw.cashout_fee_units as i128);
    let imbalance_units: Units = imbalance_i.clamp(i64::MIN as i128, i64::MAX as i128) as Units;

    let is_non_cashout = raw.cashout_fee_units == 0
        && !raw.events.iter().any(|e| e.action == ActionKind::CashOut);
    let is_single_board_non_cashout =
        is_non_cashout && !raw.is_rit && !raw.is_two_boards && raw.boards.num_boards <= 1;
    let exact_layers = if is_non_cashout {
        let mut folded_mask = 0u32;
        let mut eff_ante = vec![0 as Units; n];
        let mut eff_dead = vec![0 as Units; n];
        let mut live_in = vec![0 as Units; n];
        for i in 0..n.min(32) {
            if folded[i] || sitting_out[i] {
                folded_mask |= 1u32 << i;
            }
            let net_put = (invested_total[i] - returned_total[i]).max(0);
            eff_ante[i] = ante_in[i].min(net_put);
            let rem_after_ante = (net_put - eff_ante[i]).max(0);
            eff_dead[i] = dead_blind_in[i].min(rem_after_ante);
            live_in[i] = (rem_after_ante - eff_dead[i]).max(0);
        }
        crate::pot_layers::compute_exact_pot_layers(
            n.min(32),
            &eff_ante,
            &eff_dead,
            &live_in,
            folded_mask,
        )
    } else {
        Vec::new()
    };

    let winners_collected: Vec<Units> = collected_total.iter().copied().filter(|&c| c > 0).collect();
    let winners_count = winners_collected.len();
    let has_split_pot = match raw_text_collect_has_same_pot_split(&raw.raw_text) {
        Some((explicit_split, has_untagged)) => {
            explicit_split
                || (has_untagged
                    && winners_count >= 2
                    && (!is_single_board_non_cashout
                        || crate::pot_layers::untagged_collects_indicate_split(
                            &exact_layers,
                            &winners_collected,
                            fees_total,
                            raw.splash_dropped_units,
                            chip_tolerance,
                        )))
        }
        None => {
            winners_count >= 2
                && (!is_single_board_non_cashout
                    || crate::pot_layers::untagged_collects_indicate_split(
                        &exact_layers,
                        &winners_collected,
                        fees_total,
                        raw.splash_dropped_units,
                        chip_tolerance,
                    ))
        }
    };
    let allow_rounding = (has_split_pot && fees_total > 0)
        || raw.is_rit
        || raw.is_two_boards
        || raw.boards.num_boards > 1
        || raw.cashout_fee_units > 0
        || raw.splash_dropped_units > 0;
    let effective_chip_tol = if allow_rounding { chip_tolerance } else { 0 };
    if (is_single_board_non_cashout && raw.splash_dropped_units == 0 && imbalance_i < 0)
        || imbalance_i.abs() > effective_chip_tol as i128
    {
        return Err(QuarantineReason::ChipImbalance {
            imbalance_units,
            bb_units: raw.bb_units,
        });
    }

    let summary_opt = if is_single_board_non_cashout && !exact_layers.is_empty() && !raw.raw_text.is_empty() {
        if raw.room == crate::Room::ClubGG {
            crate::pot_layers::parse_clubgg_declared_pots_from_raw_text(&raw.raw_text).filter(|sp| {
                let sum_decl: i128 = (sp.main_pot.unwrap_or(0) as i128)
                    + sp.side_pots.iter().map(|&x| x as i128).sum::<i128>();
                let expected_net: i128 =
                    exact_layers.iter().map(|l| l.gross_units as i128).sum::<i128>() - fees_total_i;
                1 + sp.side_pots.len() == exact_layers.len()
                    && (sum_decl - expected_net).abs() <= effective_chip_tol as i128
            })
        } else {
            let parsed_sp = crate::pot_layers::parse_declared_pots_from_raw_text(&raw.raw_text);
            if let Some(ref sp) = parsed_sp {
                if let Some(err_msg) = sp.first_error() {
                    if !crate::pot_layers::is_recovered_coinpoker_negative_rake(
                        raw.room,
                        raw.splash_dropped_units,
                        raw.rake_units,
                        sp,
                    ) {
                        return Err(QuarantineReason::ParseError(err_msg));
                    }
                }
            }
            parsed_sp
        }
    } else {
        None
    };

    if raw.room == crate::Room::Winamax && is_non_cashout {
        if let Some(reported) = raw.total_pot_reported {
            let gross_in_i = total_put_in_i + (raw.splash_dropped_units as i128);
            let net_in_i = gross_in_i - total_returned_i;
            let rep_i = reported as i128;
            let mut min_diff = [
                gross_in_i,
                net_in_i,
                gross_in_i - fees_total_i,
                net_in_i - fees_total_i,
            ]
            .into_iter()
            .map(|t| (rep_i - t).abs())
            .min()
            .unwrap_or(0);
            if raw.splash_dropped_units > 0 {
                let no_splash = [
                    total_put_in_i,
                    total_put_in_i - total_returned_i,
                    total_put_in_i - fees_total_i,
                ]
                .into_iter()
                .map(|t| (rep_i - t).abs())
                .min()
                .unwrap_or(i128::MAX);
                min_diff = min_diff.min(no_splash);
            }
            if min_diff > (effective_chip_tol as i128) {
                return Err(QuarantineReason::ChipImbalance {
                    imbalance_units: min_diff.clamp(1, i64::MAX as i128) as Units,
                    bb_units: raw.bb_units,
                });
            }
        }
    }

    let mut explicit_seat_layer = if is_single_board_non_cashout && !exact_layers.is_empty() {
        crate::pot_layers::try_extract_all_single_board_collects_from_raw_text(
            &raw.seats,
            &raw.raw_text,
        )
        .map_err(QuarantineReason::ParseError)?;
        if raw.room == crate::Room::Winamax && total_returned > 0 {
            // Winamax omits "Uncalled bet returned" and writes uncalled returns (or split main +
            // uncalled combined) as `collected X from side pot K`, so raw-text layer tags disagree
            // with `exact_layers` after synthetic `UncalledReturn` deduction.
            Vec::new()
        } else {
            crate::pot_layers::extract_explicit_seat_layers_from_raw_text_normalized(
                &raw.seats,
                &raw.raw_text,
                raw.room,
                fees_total,
                (total_put_in as i128) - (total_returned as i128),
                chip_tolerance,
                &collected_total,
            )
        }
    } else {
        Vec::new()
    };
    let winamax_collapsed_layer_tags = raw.room == crate::Room::Winamax
        && !explicit_seat_layer.is_empty()
        && ({
            let mut sum_by_seat = vec![0i128; collected_total.len()];
            for &(sidx, _, amt) in &explicit_seat_layer {
                if let Some(slot) = sum_by_seat.get_mut(sidx) {
                    *slot += amt.max(0) as i128;
                }
            }
            sum_by_seat
                .iter()
                .enumerate()
                .any(|(s, &es)| es > collected_total[s].max(0) as i128)
        } || explicit_seat_layer.iter().any(|&(s, r, amt)| {
            if r >= exact_layers.len() {
                return true;
            }
            let layer_eff_gross = exact_layers[r].gross_units.max(0) as i128
                + if r == 0 {
                    raw.splash_dropped_units.max(0) as i128
                } else {
                    0
                };
            (amt as i128) > layer_eff_gross
                || (s < 32 && (exact_layers[r].eligible_mask & (1u32 << s)) == 0)
        }));
    if winamax_collapsed_layer_tags {
        explicit_seat_layer.clear();
    }
    let winamax_synthetic_uncalled =
        raw.room == crate::Room::Winamax && (total_returned > 0 || winamax_collapsed_layer_tags);
    let declared_bd_opt = if winamax_synthetic_uncalled {
        None
    } else {
        summary_opt.as_ref().and_then(|sp| {
            if sp.main_pot.is_some() || !sp.side_pots.is_empty() {
                Some(crate::pot_layers::DeclaredPotBreakdown {
                    main_pot: sp.main_pot,
                    side_pots: &sp.side_pots,
                })
            } else {
                None
            }
        })
    };
    if raw.room == crate::Room::GGPoker
        && raw.format.is_tournament()
        && exact_layers.len() == 1
        && declared_bd_opt.is_none()
        && explicit_seat_layer.iter().any(|&(_, r, _)| r == 0)
        && explicit_seat_layer.iter().any(|&(_, r, _)| r == 1)
        && !explicit_seat_layer.iter().any(|&(_, r, _)| r >= 2)
    {
        for item in &mut explicit_seat_layer {
            if item.1 == 1 {
                item.1 = 0;
            }
        }
    }
    let mut resolved_partial_net: Option<Vec<Units>> = None;

    if is_single_board_non_cashout && !exact_layers.is_empty() {
        let has_raked_uncontested_excess = winners_count == 1
            && fees_total > 0
            && exact_layers
                .iter()
                .any(|l| l.eligible_mask.count_ones() == 1 && l.gross_units <= fees_total);
        if !has_raked_uncontested_excess {
            let nlh_ctx = crate::pot_layers::compute_nlh_showdown_context(
                raw.game_type,
                &raw.seats,
                &raw.boards,
                false,
            );
            match crate::pot_layers::check_joint_payout_feasibility_and_resolve_net(
                &exact_layers,
                &collected_total,
                &explicit_seat_layer,
                fees_total,
                raw.splash_dropped_units,
                chip_tolerance,
                raw.currency == crate::Currency::Chips,
                declared_bd_opt,
                nlh_ctx.as_ref().map(|c| c.ranks.as_slice()),
                nlh_ctx.as_ref(),
            ) {
                Ok((_, partial_resolved)) => {
                    resolved_partial_net = partial_resolved;
                }
                Err(excess) => {
                    if !(raw.room == crate::Room::Wpn
                        && excess == 1
                        && fees_total == 0
                        && raw.splash_dropped_units == 0
                        && exact_layers.len() == 1
                        && winners_count >= 3
                        && crate::pot_layers::is_wpn_single_pot_full_rem_split(
                            &exact_layers[0],
                            &collected_total,
                            &explicit_seat_layer,
                            winners_count,
                            nlh_ctx.as_ref().map(|c| c.ranks.as_slice()),
                        ))
                    {
                        return Err(QuarantineReason::ChipImbalance {
                            imbalance_units: excess,
                            bb_units: raw.bb_units,
                        });
                    }
                }
            }
        } else {
            let layer_tol = if allow_rounding { effective_chip_tol } else { 0 };
            if let Err(excess) = crate::pot_layers::check_payout_allocation_feasible(
                &exact_layers,
                &collected_total,
                raw.splash_dropped_units,
                layer_tol,
            ) {
                return Err(QuarantineReason::ChipImbalance {
                    imbalance_units: excess,
                    bb_units: raw.bb_units,
                });
            }
        }
    } else if is_non_cashout && !exact_layers.is_empty() {
        let layer_tol = if fees_total > 0 || raw.splash_dropped_units > 0 {
            effective_chip_tol
        } else {
            0
        };
        if let Err(excess) = crate::pot_layers::check_payout_allocation_feasible(
            &exact_layers,
            &collected_total,
            raw.splash_dropped_units,
            layer_tol,
        ) {
            return Err(QuarantineReason::ChipImbalance {
                imbalance_units: excess,
                bb_units: raw.bb_units,
            });
        }
    }

    let declared_net_layers = if is_single_board_non_cashout && !exact_layers.is_empty() {
        if let Some(bd) = declared_bd_opt {
            let eff_g: Vec<i128> = exact_layers
                .iter()
                .enumerate()
                .map(|(r, l)| {
                    l.gross_units as i128
                        + if r == 0 {
                            raw.splash_dropped_units.max(0) as i128
                        } else {
                            0
                        }
                })
                .collect();
            match crate::pot_layers::classify_declared_pot_layers(
                &eff_g,
                fees_total_i.max(0),
                raw.splash_dropped_units.max(0) as i128,
                chip_tolerance,
                Some(bd),
            ) {
                crate::pot_layers::ClassifiedDeclaredPots::Net(v) => {
                    if v.len() >= 2 {
                        v
                    } else if v.len() == 1 {
                        let expected_single_net = (eff_g[0] - fees_total_i.max(0))
                            .max(0)
                            .clamp(0, i64::MAX as i128)
                            as Units;
                        if v[0] != expected_single_net {
                            v
                        } else {
                            Vec::new()
                        }
                    } else {
                        Vec::new()
                    }
                }
                crate::pot_layers::ClassifiedDeclaredPots::PartialNet(p) => {
                    resolved_partial_net.unwrap_or_else(|| {
                        crate::pot_layers::resolve_partial_declared_net_layers_with_explicit(
                            &eff_g,
                            fees_total_i.max(0),
                            raw.splash_dropped_units.max(0) as i128,
                            &p,
                            &explicit_seat_layer,
                        )
                        .unwrap_or_default()
                    })
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let accounting = HandAccounting {
        total_put_in,
        total_returned,
        total_collected,
        rake_units: raw.rake_units,
        splash_fee_units: raw.splash_fee_units,
        splash_dropped_units: raw.splash_dropped_units,
        jackpot_units: raw.jackpot_units,
        cashout_fee_units: raw.cashout_fee_units,
        declared_net_layers,
        imbalance_units,
    };

    // Pack HandRec
    let mut hflags: u32 = 0;
    if raw.is_rit || raw.boards.num_boards > 1 {
        hflags |= hand_flags::HAS_RIT;
    }
    if raw.is_two_boards {
        hflags |= hand_flags::HAS_TWO_BOARDS;
    }
    if raw.straddle_units > 0 {
        hflags |= hand_flags::HAS_STRADDLE;
    }
    if raw.is_bomb_pot {
        hflags |= hand_flags::HAS_BOMB_POT;
    }
    if matches!(raw.format, GameFormat::Pko | GameFormat::MysteryBounty)
        || (raw.format == GameFormat::BattleRoyale && raw.table_max >= 6)
        || raw.bounty_pool_cents > 0
        || raw.seats.iter().any(|s| s.bounty > 0)
    {
        hflags |= hand_flags::HAS_PKO;
    }
    if raw.buyin_known || raw.buyin_cents > 0 {
        hflags |= hand_flags::BUYIN_KNOWN;
    }
    if raw.seats.iter().filter(|s| !s.hole_cards.is_empty()).count() >= 2 {
        hflags |= hand_flags::HAS_EXPOSED_CARDS;
    }
    if has_dead_sb {
        hflags |= hand_flags::HAS_DEAD_SB;
    }
    if is_hu_table {
        hflags |= hand_flags::IS_HU_TABLE;
    }
    if raw.splash_dropped_units > 0 || raw.splash_fee_units > 0 {
        hflags |= hand_flags::HAS_SPLASH;
    }
    if raw.cashout_fee_units != 0 || raw.events.iter().any(|e| e.action == ActionKind::CashOut) {
        hflags |= hand_flags::HAS_CASHOUT;
    }
    if raw.fixed_short_bb {
        hflags |= hand_flags::FIXED_SHORT_BB;
    }
    if any_timings {
        hflags |= hand_flags::HAS_TIMINGS;
    }
    if raw.format.is_tournament()
        && !raw.seats.iter().any(|s| s.bounty > 0)
        && crate::raw_text_has_bounty_elim_award(&raw.raw_text)
    {
        hflags |= hand_flags::HAS_BOUNTY_ELIM;
    }

    let mut flat_boards = [NO_CARD.0; 15];
    for b in 0..3 {
        for c in 0..5 {
            flat_boards[b * 5 + c] = raw.boards.boards[b][c].0;
        }
    }

    let hand_rec = HandRec {
        hand_uid,
        dedup_key: compute_hand_dedup_key(raw.room, &raw.room_hand_id),
        timestamp_utc: raw.timestamp_utc,
        sb_units: raw.sb_units,
        bb_units: raw.bb_units,
        ante_units: raw.ante_units,
        straddle_units: raw.straddle_units,
        rake_units: raw.rake_units,
        splash_units: raw.splash_dropped_units - raw.splash_fee_units,
        event_offset: 0,
        upload_id,
        flags: hflags,
        buyin_cents: raw.buyin_cents,
        bounty_pool_cents: raw.bounty_pool_cents,
        event_count: out_events.len().min(u16::MAX as usize) as u16,
        tournament_level: raw.tournament_level,
        room_id: raw.room as u8,
        game_type: raw.game_type as u8,
        format: raw.format as u8,
        currency: raw.currency as u8,
        table_max: raw.table_max,
        n_players: n as u8,
        button_seat: raw.button_seat,
        num_boards: raw.boards.num_boards,
        board_lens: raw.boards.lens,
        buyin_currency: raw.buyin_currency as u8,
        boards: flat_boards,
        _pad1: 0,
        board_texture_bits: 0,
        raw_entry_idx: 0,
    };

    // Proportional rake attribution (weighted contributed) per seat
    let net_put_in_total: Units = (0..n)
        .map(|i| (invested_total[i] - returned_total[i]).max(0))
        .sum();

    let mut players = Vec::with_capacity(n);
    for (i, s) in raw.seats.into_iter().enumerate() {
        let net_units = collected_total[i] + returned_total[i] - invested_total[i];
        let contrib = (invested_total[i] - returned_total[i]).max(0);
        let rake_share = if net_put_in_total > 0 && raw.rake_units > 0 {
            ((raw.rake_units as i128 * contrib as i128) / net_put_in_total as i128) as Units
        } else {
            0
        };
        let mut hcards = [Card::NONE.0; 6];
        for (k, &c) in s.hole_cards.as_slice().iter().enumerate() {
            hcards[k] = c.0;
        }
        let rec = PlayerHandRec {
            player_id: 0, // assigned by pd-storage player table
            hand_uid,
            hand_local_idx: 0,
            upload_id,
            starting_stack: s.starting_stack,
            bounty_units: s.bounty,
            net_units,
            ev_net_units: net_units, // overwritten by pd-equity when all-in EV applies
            rake_units: rake_share,
            splash_units: 0,
            preflop_flags: pf_bits[i],
            seat_idx: i as u8,
            seat_no: s.seat_no,
            position: positions[i] as u8,
            hole_len: s.hole_cards.len,
            hole_cards: hcards,
            flop_hand_class: 0,
            turn_hand_class: 0,
            river_hand_class: 0,
            _pad: [0; 3],
        };
        players.push(CanonicalPlayer {
            player_name: s.player_name,
            rec,
            total_put_in: invested_total[i],
            total_returned: returned_total[i],
            total_collected: collected_total[i],
            folded_street: if folded_street[i].is_some() {
                folded_street[i]
            } else if sitting_out[i] {
                Some(Street::Preflop)
            } else {
                None
            },
            is_allin: is_allin_seat[i],
            allin_street: allin_street[i],
        });
    }

    Ok(CanonicalHand {
        hand_rec,
        events: out_events,
        players,
        accounting,
        room_hand_id: raw.room_hand_id,
        tournament_id: raw.tournament_id,
        table_name: raw.table_name,
        raw_text: raw.raw_text,
    })
}

#[allow(clippy::too_many_arguments)]
fn record_decision_opportunities(
    street: Street,
    idx: usize,
    preflop_raise_count: u8,
    preflop_limp_seen: bool,
    pfa_seat: u8,
    flop_full_bet_count: u8,
    flop_first_bettor: u8,
    current_bet: Units,
    actor_street_bet: Units,
    raise_avail: bool,
    action: ActionKind,
    pf_bits: &mut [u64],
) {
    match street {
        Street::Preflop => {
            if preflop_raise_count == 0 && !preflop_limp_seen && action != ActionKind::Check {
                pf_bits[idx] |= pf_flags::RFI_OPP | pf_flags::LIMP_OPP;
            } else if preflop_raise_count == 1 && current_bet > actor_street_bet {
                if raise_avail {
                    pf_bits[idx] |= pf_flags::THREE_BET_OPP;
                }
                if action == ActionKind::Call && (pf_bits[idx] & pf_flags::VPIP) == 0 {
                    pf_bits[idx] |= pf_flags::COLD_CALL;
                }
            } else if preflop_raise_count == 2 && current_bet > actor_street_bet {
                if raise_avail {
                    pf_bits[idx] |= pf_flags::FOUR_BET_OPP;
                }
                if (pf_bits[idx] & pf_flags::PFR) != 0 {
                    pf_bits[idx] |= pf_flags::FOLD_TO_3BET_OPP;
                    if action == ActionKind::Fold {
                        pf_bits[idx] |= pf_flags::FOLD_TO_3BET;
                    } else if action == ActionKind::Call {
                        pf_bits[idx] |= pf_flags::CALL_3BET;
                    }
                }
            }
        }
        Street::Flop => {
            if flop_full_bet_count == 0 && current_bet == 0 && pfa_seat == idx as u8 {
                pf_bits[idx] |= pf_flags::CBET_FLOP_OPP;
            } else if flop_full_bet_count == 1
                && flop_first_bettor == pfa_seat
                && current_bet > actor_street_bet
                && actor_street_bet == 0
                && pfa_seat != idx as u8
            {
                if (pf_bits[idx] & pf_flags::FOLD_TO_CBET_FLOP_OPP) == 0 {
                    pf_bits[idx] |= pf_flags::FOLD_TO_CBET_FLOP_OPP;
                    if action == ActionKind::Fold {
                        pf_bits[idx] |= pf_flags::FOLD_TO_CBET_FLOP;
                    }
                }
            }
        }
        _ => {}
    }
}

/// Inspects raw hand text `" collected ... from ..."` lines and returns
/// `Some((explicit_same_pot_split, saw_untagged))` when collect lines are present.
fn raw_text_collect_has_same_pot_split(raw_text: &str) -> Option<(bool, bool)> {
    if raw_text.is_empty() {
        return None;
    }
    let mut buckets: Vec<((u8, u16), &str)> = Vec::new();
    let mut saw_collect = false;
    let mut explicit_split = false;
    let mut saw_untagged = false;
    for raw_line in raw_text.lines() {
        let l = raw_line.trim_end();
        if l == "*** SUMMARY ***" {
            break;
        }
        let Some(col_pos) = l.find(" collected ") else {
            continue;
        };
        let actor = l[..col_pos].trim_end();
        let tail = &l[col_pos + " collected ".len()..];
        let Some(from_pos) = tail.find(" from ") else {
            continue;
        };
        saw_collect = true;
        let rest_norm = tail[from_pos + " from ".len()..].trim();
        let is_side = crate::pot_layers::contains_side_pot_kw(rest_norm);
        let bidx: u8 = crate::pot_layers::parse_collect_board_idx_strict(
            rest_norm,
            0,
            false,
            is_side,
            true,
        )
        .unwrap_or(0);
        if let Ok(Some(bucket_idx)) = crate::pot_layers::parse_collect_pot_bucket_strict(rest_norm) {
            let pot_key: u16 = if bucket_idx > 0 {
                100 + (bucket_idx as u16)
            } else {
                1
            };
            if let Some((_, first_actor)) = buckets.iter().find(|&&(k, _)| k == (bidx, pot_key)) {
                if *first_actor != actor {
                    explicit_split = true;
                }
            } else {
                buckets.push(((bidx, pot_key), actor));
            }
        } else {
            saw_untagged = true;
        }
    }
    if saw_collect {
        Some((explicit_split, saw_untagged))
    } else {
        None
    }
}

#[cfg(test)]
mod short_deck_position_tests {
    use super::*;
    use crate::{BoardSet, Currency, HoleCards, RawEvent, RawSeat};

    #[test]
    fn short_deck_button_blind_assigns_btn_and_no_sb_bb() {
        let mut raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "sd_pos_1".into(),
            tournament_id: None,
            table_name: "SD6".into(),
            game_type: GameType::ShortDeck,
            format: GameFormat::Cash,
            currency: Currency::Eur,
            table_max: 6,
            button_seat: 5,
            timestamp_utc: 1700000000,
            sb_units: 0,
            bb_units: 1000,
            ante_units: 1000,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: (1..=6u8)
                .map(|sno| RawSeat {
                    seat_no: sno,
                    player_name: format!("P{sno}"),
                    starting_stack: 100_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: sno == 5,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                })
                .collect(),
            events: vec![
                RawEvent::simple(5, Street::Preflop, ActionKind::PostBb, 1000),
                // Seat 3 newly seated posting an extra button/big blind must NOT turn ring[1..2] into SB/BB!
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 1000),
            ],
            boards: BoardSet::EMPTY,
            raw_text: String::new(),
        };
        for sno in 1..=6u8 {
            raw.events.push(RawEvent::simple(sno, Street::Preflop, ActionKind::PostAnte, 1000));
        }
        let (positions, extra, is_hu, dead_sb) = assign_positions(&raw);
        assert!(!is_hu);
        assert!(!dead_sb);
        // Seat 5 (idx 4) = BTN with BB_ON_BTN; clockwise: 6=UTG, 1=UTG1, 2=LJ, 3=HJ, 4=CO
        assert_eq!(positions[4], Position::Btn);
        assert_ne!(extra[4] & pf_flags::BB_ON_BTN, 0);
        assert_eq!(positions[5], Position::Utg);
        assert_eq!(positions[0], Position::Utg1);
        assert_eq!(positions[1], Position::Lj);
        assert_eq!(positions[2], Position::Hj);
        assert_eq!(positions[3], Position::Co);
        assert!(!positions.contains(&Position::Sb));
        assert!(!positions.contains(&Position::Bb));
    }

    #[test]
    fn short_deck_hu_assigns_btn_co_and_marks_walk() {
        let raw = RawParsedHand {
            room: Room::CoinPoker,
            room_hand_id: "sd_hu_walk".into(),
            tournament_id: None,
            table_name: "SDHU".into(),
            game_type: GameType::ShortDeck,
            format: GameFormat::Cash,
            currency: Currency::Usdt,
            table_max: 6,
            button_seat: 2,
            timestamp_utc: 1700000000,
            sb_units: 0,
            bb_units: 2000,
            ante_units: 2000,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(6000),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "COPlayer".into(),
                    starting_stack: 100_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Hero".into(),
                    starting_stack: 100_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostAnte, 2000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, 2000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 2000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 6000),
            ],
            boards: BoardSet::EMPTY,
            raw_text: String::new(),
        };
        let (positions, extra, is_hu, _) = assign_positions(&raw);
        assert!(is_hu);
        assert_eq!(positions[0], Position::Co);
        assert_eq!(positions[1], Position::Btn);
        assert_ne!(extra[1] & pf_flags::BB_ON_BTN, 0);
        assert_eq!(extra[1] & pf_flags::SB_ON_BTN, 0);
        let ch = canonicalize_and_verify(raw, 1, 1).expect("canonicalize HU SD walk");
        assert_eq!(ch.players[0].rec.position, Position::Co as u8);
        assert_eq!(ch.players[1].rec.position, Position::Btn as u8);
        assert_ne!(ch.players[1].rec.preflop_flags & pf_flags::BB_WALK, 0);
    }
}
