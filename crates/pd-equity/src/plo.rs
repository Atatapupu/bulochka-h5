use crate::ffi::{ensure_init, eval_r4s_unchecked, EquityError};
use pd_model::Card;
use serde::{Deserialize, Serialize};

/// Precomputed 3-of-5 board index triples (`C(5, 3) = 10`).
const TRIPLES_5: [[usize; 3]; 10] = [
    [0, 1, 2],
    [0, 1, 3],
    [0, 1, 4],
    [0, 2, 3],
    [0, 2, 4],
    [0, 3, 4],
    [1, 2, 3],
    [1, 2, 4],
    [1, 3, 4],
    [2, 3, 4],
];

/// Precomputed 3-of-4 board index triples (`C(4, 3) = 4`).
const TRIPLES_4: [[usize; 3]; 4] = [[0, 1, 2], [0, 1, 3], [0, 2, 3], [1, 2, 3]];

/// Precomputed 3-of-3 board index triple (`C(3, 3) = 1`).
const TRIPLES_3: [[usize; 3]; 1] = [[0, 1, 2]];

/// Fast deterministic SplitMix64 PRNG (zero external dependencies, platform-independent).
#[inline]
pub(crate) fn splitmix64_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Fast internal Omaha evaluator ("must use EXACTLY 2 hole cards + EXACTLY 3 board cards").
/// Caller must have called `ensure_init()` and verified `2 <= hole.len() <= 6`, `3 <= board.len() <= 5`,
/// and all card codes `< 52`.
#[inline]
pub(crate) fn eval_omaha_r4s_fast(hole: &[u8], board: &[u8]) -> u32 {
    let triples: &[[usize; 3]] = match board.len() {
        5 => &TRIPLES_5,
        4 => &TRIPLES_4,
        3 => &TRIPLES_3,
        _ => return 0,
    };
    let h = hole.len();
    let mut best = 0u32;
    let mut five = [0u8; 5];

    for i in 0..h {
        five[0] = hole[i];
        for j in (i + 1)..h {
            five[1] = hole[j];
            for &[a, b, c] in triples {
                five[2] = board[a];
                five[3] = board[b];
                five[4] = board[c];
                let sc = unsafe { eval_r4s_unchecked(&five) };
                if sc > best {
                    best = sc;
                }
            }
        }
    }
    best
}

/// Exact Omaha (PLO4 / PLO5 / PLO6) hand evaluator in R4S encoding (`(rank << 2) | suit`).
/// Evaluates all `C(hole.len(), 2) * C(board.len(), 3)` valid 5-card combinations via `eq_eval_r4s`.
pub fn eval_omaha_r4s(hole: &[u8], board: &[u8]) -> Result<u32, EquityError> {
    if hole.len() < 2 || hole.len() > 6 {
        return Err(EquityError::InvalidHoleLength(hole.len()));
    }
    if board.len() < 3 || board.len() > 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    let mut mask = 0u64;
    for &c in hole.iter().chain(board.iter()) {
        if c >= 52 {
            return Err(EquityError::InvalidCard(c));
        }
        let bit = 1u64 << c;
        if (mask & bit) != 0 {
            return Err(EquityError::DuplicateCard(c));
        }
        mask |= bit;
    }
    ensure_init();
    Ok(eval_omaha_r4s_fast(hole, board))
}

/// Exact Omaha (PLO4 / PLO5 / PLO6) hand evaluator using `pd_model::Card`.
pub fn eval_omaha_cards(hole: &[Card], board: &[Card]) -> Result<u32, EquityError> {
    if hole.len() < 2 || hole.len() > 6 {
        return Err(EquityError::InvalidHoleLength(hole.len()));
    }
    if board.len() < 3 || board.len() > 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    let mut h_raw = [0u8; 6];
    let mut b_raw = [0u8; 5];
    for (i, &c) in hole.iter().enumerate() {
        h_raw[i] = c.0;
    }
    for (i, &c) in board.iter().enumerate() {
        b_raw[i] = c.0;
    }
    eval_omaha_r4s(&h_raw[..hole.len()], &b_raw[..board.len()])
}

/// Detailed Omaha evaluation returning `(best_score, winning_2_hole_cards, winning_3_board_cards)`.
pub fn eval_omaha_best_combo(
    hole: &[Card],
    board: &[Card],
) -> Result<(u32, [Card; 2], [Card; 3]), EquityError> {
    if hole.len() < 2 || hole.len() > 6 {
        return Err(EquityError::InvalidHoleLength(hole.len()));
    }
    if board.len() < 3 || board.len() > 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    let mut mask = 0u64;
    for &c in hole.iter().chain(board.iter()) {
        if !c.is_valid() {
            return Err(EquityError::InvalidCard(c.0));
        }
        let bit = 1u64 << c.0;
        if (mask & bit) != 0 {
            return Err(EquityError::DuplicateCard(c.0));
        }
        mask |= bit;
    }
    ensure_init();

    let triples: &[[usize; 3]] = match board.len() {
        5 => &TRIPLES_5,
        4 => &TRIPLES_4,
        3 => &TRIPLES_3,
        _ => unreachable!(),
    };
    let mut best = 0u32;
    let mut best_hole = [hole[0], hole[1]];
    let mut best_board = [board[0], board[1], board[2]];
    let mut five = [0u8; 5];

    for i in 0..hole.len() {
        five[0] = hole[i].0;
        for j in (i + 1)..hole.len() {
            five[1] = hole[j].0;
            for &[a, b, c] in triples {
                five[2] = board[a].0;
                five[3] = board[b].0;
                five[4] = board[c].0;
                let sc = unsafe { eval_r4s_unchecked(&five) };
                if sc > best {
                    best = sc;
                    best_hole = [hole[i], hole[j]];
                    best_board = [board[a], board[b], board[c]];
                }
            }
        }
    }
    Ok((best, best_hole, best_board))
}

/// Result of a single-board PLO showdown across `N` players.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PloShowdownResult {
    pub scores: Vec<u32>,
    pub winners: Vec<usize>,
    pub shares: Vec<f64>,
}

/// Evaluate a single 5-card showdown board for `hands` (each 4..=6 cards in R4S encoding).
pub fn plo_board_showdown(
    hands: &[&[u8]],
    board: &[u8],
) -> Result<PloShowdownResult, EquityError> {
    if hands.is_empty() {
        return Err(EquityError::InvalidPlayerCount(0));
    }
    if board.len() != 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    let mut mask = 0u64;
    for &c in board {
        if c >= 52 {
            return Err(EquityError::InvalidCard(c));
        }
        let bit = 1u64 << c;
        if (mask & bit) != 0 {
            return Err(EquityError::DuplicateCard(c));
        }
        mask |= bit;
    }
    for h in hands {
        if h.len() < 2 || h.len() > 6 {
            return Err(EquityError::InvalidHoleLength(h.len()));
        }
        for &c in *h {
            if c >= 52 {
                return Err(EquityError::InvalidCard(c));
            }
            let bit = 1u64 << c;
            if (mask & bit) != 0 {
                return Err(EquityError::DuplicateCard(c));
            }
            mask |= bit;
        }
    }

    ensure_init();
    let mut scores = Vec::with_capacity(hands.len());
    let mut max_sc = 0u32;
    for h in hands {
        let sc = eval_omaha_r4s_fast(h, board);
        if sc > max_sc {
            max_sc = sc;
        }
        scores.push(sc);
    }

    let mut winners = Vec::new();
    for (idx, &sc) in scores.iter().enumerate() {
        if sc == max_sc {
            winners.push(idx);
        }
    }
    let share = 1.0 / (winners.len() as f64);
    let mut shares = vec![0.0; hands.len()];
    for &w in &winners {
        shares[w] = share;
    }

    Ok(PloShowdownResult {
        scores,
        winners,
        shares,
    })
}

/// Evaluate multi-board PLO showdown (RIT 1..3 boards or ClubGG `2x BOARD`) across `hands`,
/// returning each player's average pot share across all boards (sums to `1.0`).
pub fn plo_multi_board_showdown(
    hands: &[&[u8]],
    boards: &[&[u8]],
) -> Result<Vec<f64>, EquityError> {
    if hands.is_empty() {
        return Err(EquityError::InvalidPlayerCount(0));
    }
    if boards.is_empty() || boards.len() > 3 {
        return Err(EquityError::InvalidBoardLength(boards.len()));
    }
    let mut total_shares = vec![0.0; hands.len()];
    for b in boards {
        let res = plo_board_showdown(hands, b)?;
        for (i, s) in res.shares.into_iter().enumerate() {
            total_shares[i] += s;
        }
    }
    let denom = boards.len() as f64;
    for s in &mut total_shares {
        *s /= denom;
    }
    Ok(total_shares)
}

fn build_plo_deck(
    hands: &[&[u8]],
    board: &[u8],
    extra_dead: &[u8],
) -> Result<(Vec<u8>, u64), EquityError> {
    if hands.len() < 2 {
        return Err(EquityError::InvalidPlayerCount(hands.len()));
    }
    if board.len() > 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    let mut dead = 0u64;
    for h in hands {
        if h.len() < 2 || h.len() > 6 {
            return Err(EquityError::InvalidHoleLength(h.len()));
        }
        for &c in *h {
            if c >= 52 {
                return Err(EquityError::InvalidCard(c));
            }
            let bit = 1u64 << c;
            if (dead & bit) != 0 {
                return Err(EquityError::DuplicateCard(c));
            }
            dead |= bit;
        }
    }
    for &c in board {
        if c >= 52 {
            return Err(EquityError::InvalidCard(c));
        }
        let bit = 1u64 << c;
        if (dead & bit) != 0 {
            return Err(EquityError::DuplicateCard(c));
        }
        dead |= bit;
    }
    for &c in extra_dead {
        if c >= 52 {
            return Err(EquityError::InvalidCard(c));
        }
        dead |= 1u64 << c;
    }

    let mut deck = Vec::with_capacity(52);
    for c in 0..52u8 {
        if ((dead >> c) & 1) == 0 {
            deck.push(c);
        }
    }
    Ok((deck, dead))
}

#[inline]
fn accumulate_board_shares(hands: &[&[u8]], board5: &[u8; 5], acc: &mut [f64]) {
    let mut scores = [0u32; 10];
    let n = hands.len();
    let mut max_sc = 0u32;
    for i in 0..n {
        let sc = eval_omaha_r4s_fast(hands[i], board5);
        scores[i] = sc;
        if sc > max_sc {
            max_sc = sc;
        }
    }
    let mut winners = 0u32;
    for i in 0..n {
        if scores[i] == max_sc {
            winners += 1;
        }
    }
    let share = 1.0 / (winners as f64);
    for i in 0..n {
        if scores[i] == max_sc {
            acc[i] += share;
        }
    }
}

/// Exact PLO4 / PLO5 / PLO6 multiway equity by full enumeration of all remaining board cards.
/// `extra_dead` may specify known cards from a sibling board (e.g. ClubGG `2x BOARD`).
pub fn plo_equity_exact(
    hands: &[&[u8]],
    board: &[u8],
    extra_dead: &[u8],
) -> Result<Vec<f64>, EquityError> {
    if hands.len() > 10 {
        return Err(EquityError::InvalidPlayerCount(hands.len()));
    }
    let (deck, _) = build_plo_deck(hands, board, extra_dead)?;
    let need = 5 - board.len();
    if deck.len() < need {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }

    ensure_init();
    let mut acc = vec![0.0f64; hands.len()];
    let mut b5 = [0u8; 5];
    b5[..board.len()].copy_from_slice(board);
    let mut count = 0u64;

    match need {
        0 => {
            accumulate_board_shares(hands, &b5, &mut acc);
            count = 1;
        }
        1 => {
            for &c0 in &deck {
                b5[4] = c0;
                accumulate_board_shares(hands, &b5, &mut acc);
                count += 1;
            }
        }
        2 => {
            for i in 0..deck.len() {
                b5[3] = deck[i];
                for j in (i + 1)..deck.len() {
                    b5[4] = deck[j];
                    accumulate_board_shares(hands, &b5, &mut acc);
                    count += 1;
                }
            }
        }
        3 => {
            for i in 0..deck.len() {
                b5[2] = deck[i];
                for j in (i + 1)..deck.len() {
                    b5[3] = deck[j];
                    for k in (j + 1)..deck.len() {
                        b5[4] = deck[k];
                        accumulate_board_shares(hands, &b5, &mut acc);
                        count += 1;
                    }
                }
            }
        }
        4 => {
            for i in 0..deck.len() {
                b5[1] = deck[i];
                for j in (i + 1)..deck.len() {
                    b5[2] = deck[j];
                    for k in (j + 1)..deck.len() {
                        b5[3] = deck[k];
                        for l in (k + 1)..deck.len() {
                            b5[4] = deck[l];
                            accumulate_board_shares(hands, &b5, &mut acc);
                            count += 1;
                        }
                    }
                }
            }
        }
        5 => {
            for i in 0..deck.len() {
                b5[0] = deck[i];
                for j in (i + 1)..deck.len() {
                    b5[1] = deck[j];
                    for k in (j + 1)..deck.len() {
                        b5[2] = deck[k];
                        for l in (k + 1)..deck.len() {
                            b5[3] = deck[l];
                            for m in (l + 1)..deck.len() {
                                b5[4] = deck[m];
                                accumulate_board_shares(hands, &b5, &mut acc);
                                count += 1;
                            }
                        }
                    }
                }
            }
        }
        _ => unreachable!(),
    }

    if count > 0 {
        let inv = 1.0 / (count as f64);
        for x in &mut acc {
            *x *= inv;
        }
    }
    Ok(acc)
}

/// Deterministic seeded Monte Carlo multiway PLO4 / PLO5 / PLO6 equity (zero drift across runs).
pub fn plo_equity_mc(
    hands: &[&[u8]],
    board: &[u8],
    extra_dead: &[u8],
    iters: u32,
    seed: u64,
) -> Result<Vec<f64>, EquityError> {
    if hands.len() > 10 {
        return Err(EquityError::InvalidPlayerCount(hands.len()));
    }
    if board.len() == 5 {
        return plo_equity_exact(hands, board, extra_dead);
    }
    if iters == 0 {
        return Err(EquityError::InvalidIterations(0));
    }
    let (mut deck, _) = build_plo_deck(hands, board, extra_dead)?;
    let need = 5 - board.len();
    if deck.len() < need {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }

    ensure_init();
    let mut acc = vec![0.0f64; hands.len()];
    let mut b5 = [0u8; 5];
    b5[..board.len()].copy_from_slice(board);
    let mut rng = seed ^ 0xD6E8_FEB8_6659_FD93;
    let dlen = deck.len();

    for _ in 0..iters {
        for k in 0..need {
            let r = splitmix64_next(&mut rng);
            let j = k + ((r as usize) % (dlen - k));
            deck.swap(k, j);
            b5[board.len() + k] = deck[k];
        }
        accumulate_board_shares(hands, &b5, &mut acc);
    }

    let inv = 1.0 / (iters as f64);
    for x in &mut acc {
        *x *= inv;
    }
    Ok(acc)
}

/// ClubGG `2x BOARD` PLO equity: exact on flop/turn/river via linearity of expectation
/// (`0.5 * E[board0 | board1 dead] + 0.5 * E[board1 | board0 dead]`), deterministic MC on preflop.
pub fn plo_two_board_equity(
    hands: &[&[u8]],
    board0: &[u8],
    board1: &[u8],
    preflop_mc_iters: u32,
    seed: u64,
) -> Result<Vec<f64>, EquityError> {
    if board0.len() != board1.len() || !matches!(board0.len(), 0 | 3 | 4 | 5) {
        return Err(EquityError::InvalidBoardLength(board0.len()));
    }
    if board0.is_empty() {
        return plo_equity_mc(hands, &[], &[], preflop_mc_iters, seed);
    }
    let eq0 = plo_equity_exact(hands, board0, board1)?;
    let eq1 = plo_equity_exact(hands, board1, board0)?;
    Ok(eq0
        .into_iter()
        .zip(eq1)
        .map(|(a, b)| 0.5 * (a + b))
        .collect())
}
