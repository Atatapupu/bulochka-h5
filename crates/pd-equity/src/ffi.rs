use pd_model::Card;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::Once;

/// Number of canonical unordered 2-card combos in a 52-card deck: `C(52, 2) = 1326`.
pub const EQ_NUM_COMBOS: usize = 1326;

/// `EqBoardInfo::flags` bit 0: strong draw (flush draw or OESD / 2+ straight outs).
pub const BOARD_INFO_FLAG_STRONG_DRAW: u8 = 1 << 0;
/// `EqBoardInfo::flags` bit 1: gutshot (1-out straight draw).
pub const BOARD_INFO_FLAG_GUTSHOT: u8 = 1 << 1;
/// `EqBoardInfo::flags` bit 2: nut flush draw.
pub const BOARD_INFO_FLAG_NUT_FD: u8 = 1 << 2;

/// Error returned by safe equity/evaluator wrappers on invalid cards, lengths, or duplicates.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum EquityError {
    InvalidCard(u8),
    DuplicateCard(u8),
    InvalidBoardLength(usize),
    InvalidHoleLength(usize),
    InvalidPlayerCount(usize),
    InvalidBufferLength { expected: usize, actual: usize },
    InvalidIterations(i32),
    CError(i32),
}

impl fmt::Display for EquityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCard(c) => write!(f, "invalid card code: {c} (expected 0..52)"),
            Self::DuplicateCard(c) => write!(f, "duplicate card code: {c}"),
            Self::InvalidBoardLength(n) => write!(f, "invalid board length: {n}"),
            Self::InvalidHoleLength(n) => write!(f, "invalid hole card count: {n}"),
            Self::InvalidPlayerCount(n) => write!(f, "invalid player count: {n}"),
            Self::InvalidBufferLength { expected, actual } => {
                write!(f, "invalid buffer length: expected {expected}, got {actual}")
            }
            Self::InvalidIterations(n) => write!(f, "invalid MC iterations: {n}"),
            Self::CError(code) => write!(f, "C11 equity backend error code: {code}"),
        }
    }
}

impl std::error::Error for EquityError {}

/// Exact C-ABI result struct matching `EqResult` in `csrc/equity_c11.h`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EqResult {
    pub n: i64,
    pub win: i64,
    pub tie: i64,
    pub lose: i64,
    pub equity: f64,
}

/// Exact C-ABI struct matching `EqBoardInfo` in `csrc/equity_c11.h`.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct EqBoardInfo {
    pub n_live: i32,
    pub live: [i32; EQ_NUM_COMBOS],
    pub pct: [f32; EQ_NUM_COMBOS],
    pub flags: [u8; EQ_NUM_COMBOS],
}

impl Default for EqBoardInfo {
    fn default() -> Self {
        Self {
            n_live: 0,
            live: [0; EQ_NUM_COMBOS],
            pct: [-1.0; EQ_NUM_COMBOS],
            flags: [0; EQ_NUM_COMBOS],
        }
    }
}

impl EqBoardInfo {
    /// Slice of live combo indices (`0..1326`) on this board.
    #[inline]
    pub fn live_combos(&self) -> &[i32] {
        let len = (self.n_live.max(0) as usize).min(EQ_NUM_COMBOS);
        &self.live[..len]
    }

    /// Strength percentile in `[0.0, 1.0]` for an R4S combo `(a, b)`, or `None` if dead/invalid.
    #[inline]
    pub fn pct_of(&self, a: u8, b: u8) -> Option<f32> {
        let idx = combo_index_r4s(a, b)?;
        let p = self.pct[idx];
        if p >= 0.0 { Some(p) } else { None }
    }

    /// Draw bitflags (`BOARD_INFO_FLAG_*`) for an R4S combo `(a, b)`, or `0` if invalid/dead.
    #[inline]
    pub fn flags_of(&self, a: u8, b: u8) -> u8 {
        combo_index_r4s(a, b).map_or(0, |idx| self.flags[idx])
    }
}

unsafe extern "C" {
    pub fn eq_init_tables();
    pub fn eq_eval7_w7(cards: *const u8) -> u32;
    pub fn eq_eval7_w7_batch(cards7: *const u8, n: i32, out_scores: *mut u32);
    pub fn eq_equity_exact_w7(
        h1a: u8,
        h1b: u8,
        h2a: u8,
        h2b: u8,
        board: *const u8,
        board_len: i32,
        out: *mut EqResult,
    ) -> i32;
    pub fn eq_equity_mc_w7(
        h1a: u8,
        h1b: u8,
        h2a: u8,
        h2b: u8,
        board: *const u8,
        board_len: i32,
        iters: i32,
        seed: u32,
        out: *mut EqResult,
    ) -> i32;
    pub fn eq_eval_r4s(cards: *const u8, n: i32) -> u32;
    pub fn eq_board_info_r4s(board: *const u8, board_len: i32, out: *mut EqBoardInfo) -> i32;
    pub fn eq_hero_equity_r4s(
        board: *const u8,
        board_len: i32,
        ha: u8,
        hb: u8,
        w_combo: *const f64,
    ) -> f64;
    pub fn eq_multiway_eval_w7(
        n_alive: i32,
        holes_w7: *const u8,
        deck_w7: *const u8,
        deck_len: i32,
        known_w7: *const u8,
        known_len: i32,
        n_layers: i32,
        layer_masks: *const u16,
        layer_net: *const f64,
        mc_iters: i32,
        seed: u64,
        out_payouts: *mut f64,
    ) -> i32;
}

static INIT: Once = Once::new();

/// Thread-safe one-time initialization of the C11 lookup tables (~50 us).
#[inline]
pub fn ensure_init() {
    INIT.call_once(|| unsafe {
        eq_init_tables();
    });
}

/// Extract the 4-bit hand category (`0..=8`: HighCard..StraightFlush) from a C11 32-bit score.
#[inline]
pub const fn score_category(score: u32) -> u8 {
    ((score >> 24) & 0x0F) as u8
}

/// Lexicographic combo index `0..1326` for two distinct R4S cards (`0..52`),
/// matching `equity_c11.c` `g_combo_a / g_combo_b` ordering (`for a in 0..52, b in a+1..52`).
#[inline]
pub const fn combo_index_r4s(a: u8, b: u8) -> Option<usize> {
    if a >= 52 || b >= 52 || a == b {
        return None;
    }
    let (lo, hi) = if a < b { (a as usize, b as usize) } else { (b as usize, a as usize) };
    // Sum_{k=0}^{lo-1} (51 - k) + (hi - lo - 1) = lo * (103 - lo) / 2 + (hi - lo - 1)
    Some(lo * (103 - lo) / 2 + (hi - lo - 1))
}

/// Validate that all cards are `< 52` and pairwise distinct using a 64-bit mask.
#[inline]
pub(crate) fn validate_unique_cards(cards: &[u8]) -> Result<u64, EquityError> {
    let mut mask = 0u64;
    for &c in cards {
        if c >= 52 {
            return Err(EquityError::InvalidCard(c));
        }
        let bit = 1u64 << c;
        if (mask & bit) != 0 {
            return Err(EquityError::DuplicateCard(c));
        }
        mask |= bit;
    }
    Ok(mask)
}

/// Safe wrapper around `eq_eval7_w7`: evaluates 7 cards in W7 encoding (`rank + 13 * suit`).
/// Returns `0` if any card code is `>= 52`.
#[inline]
pub fn eval7_w7(cards: &[u8; 7]) -> u32 {
    ensure_init();
    unsafe { eq_eval7_w7(cards.as_ptr()) }
}

/// Safe batch wrapper around `eq_eval7_w7_batch`: evaluates `cards7.len()` 7-card W7 hands.
pub fn eval7_w7_batch(cards7: &[[u8; 7]]) -> Vec<u32> {
    if cards7.is_empty() {
        return Vec::new();
    }
    ensure_init();
    let mut out = vec![0u32; cards7.len()];
    // `[[u8; 7]]` has contiguous layout of `7 * len` bytes.
    let n = i32::try_from(cards7.len()).expect("batch size exceeds i32::MAX");
    unsafe {
        eq_eval7_w7_batch(cards7.as_ptr().cast::<u8>(), n, out.as_mut_ptr());
    }
    out
}

/// Zero-allocation batch wrapper around `eq_eval7_w7_batch` operating on a flat `7 * n` byte slice.
pub fn eval7_w7_batch_flat(cards7_flat: &[u8], out_scores: &mut [u32]) -> Result<(), EquityError> {
    let expected = out_scores.len().saturating_mul(7);
    if cards7_flat.len() != expected {
        return Err(EquityError::InvalidBufferLength {
            expected,
            actual: cards7_flat.len(),
        });
    }
    if out_scores.is_empty() {
        return Ok(());
    }
    ensure_init();
    let n = i32::try_from(out_scores.len()).map_err(|_| EquityError::CError(-1))?;
    unsafe {
        eq_eval7_w7_batch(cards7_flat.as_ptr(), n, out_scores.as_mut_ptr());
    }
    Ok(())
}

/// Exact heads-up equity in W7 encoding (`rank + 13 * suit`) for `board.len() in {0, 3, 4, 5}`.
pub fn equity_exact_w7(
    h1a: u8,
    h1b: u8,
    h2a: u8,
    h2b: u8,
    board: &[u8],
) -> Result<EqResult, EquityError> {
    if !matches!(board.len(), 0 | 3 | 4 | 5) {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    let mut all = [0u8; 9];
    all[0] = h1a;
    all[1] = h1b;
    all[2] = h2a;
    all[3] = h2b;
    all[4..4 + board.len()].copy_from_slice(board);
    validate_unique_cards(&all[..4 + board.len()])?;

    ensure_init();
    let mut out = EqResult::default();
    let ptr = if board.is_empty() { std::ptr::null() } else { board.as_ptr() };
    let rc = unsafe { eq_equity_exact_w7(h1a, h1b, h2a, h2b, ptr, board.len() as i32, &mut out) };
    if rc != 0 {
        return Err(EquityError::CError(rc));
    }
    Ok(out)
}

/// Deterministic Monte Carlo heads-up equity in W7 encoding (exact mulberry32 + shuffle parity).
pub fn equity_mc_w7(
    h1a: u8,
    h1b: u8,
    h2a: u8,
    h2b: u8,
    board: &[u8],
    iters: i32,
    seed: u32,
) -> Result<EqResult, EquityError> {
    if board.len() > 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    if iters < 0 {
        return Err(EquityError::InvalidIterations(iters));
    }
    let mut all = [0u8; 9];
    all[0] = h1a;
    all[1] = h1b;
    all[2] = h2a;
    all[3] = h2b;
    all[4..4 + board.len()].copy_from_slice(board);
    validate_unique_cards(&all[..4 + board.len()])?;

    ensure_init();
    let mut out = EqResult::default();
    let ptr = if board.is_empty() { std::ptr::null() } else { board.as_ptr() };
    let rc = unsafe {
        eq_equity_mc_w7(h1a, h1b, h2a, h2b, ptr, board.len() as i32, iters, seed, &mut out)
    };
    if rc != 0 {
        return Err(EquityError::CError(rc));
    }
    Ok(out)
}

/// Safe wrapper around `eq_eval_r4s`: evaluates 5..=7 cards in R4S encoding (`(rank << 2) | suit`).
/// Returns `0` if `cards.len()` is outside `5..=7` or any card code is `>= 52`.
#[inline]
pub fn eval_r4s(cards: &[u8]) -> u32 {
    if cards.len() < 5 || cards.len() > 7 {
        return 0;
    }
    ensure_init();
    unsafe { eq_eval_r4s(cards.as_ptr(), cards.len() as i32) }
}

/// Fast internal R4S evaluator assuming `ensure_init()` has already run and `cards` are valid 5..=7 cards.
#[inline]
pub(crate) unsafe fn eval_r4s_unchecked(cards: &[u8]) -> u32 {
    unsafe { eq_eval_r4s(cards.as_ptr(), cards.len() as i32) }
}

/// Safe wrapper around `eq_board_info_r4s`: computes live combos, strength percentiles, and draw flags
/// for a 3..=5 card board in R4S encoding.
pub fn board_info_r4s(board: &[u8]) -> Result<EqBoardInfo, EquityError> {
    if board.len() < 3 || board.len() > 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    validate_unique_cards(board)?;

    ensure_init();
    let mut out = EqBoardInfo::default();
    let rc = unsafe { eq_board_info_r4s(board.as_ptr(), board.len() as i32, &mut out) };
    if rc != 0 {
        return Err(EquityError::CError(rc));
    }
    Ok(out)
}

/// Safe wrapper around `eq_hero_equity_r4s`: computes hero equity vs a weighted villain combo range
/// (`w_combo` indexed by `combo_index_r4s`) on a 3..=5 card board in R4S encoding.
pub fn hero_equity_r4s(
    board: &[u8],
    ha: u8,
    hb: u8,
    w_combo: &[f64; EQ_NUM_COMBOS],
) -> Result<f64, EquityError> {
    if board.len() < 3 || board.len() > 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    let mut all = [0u8; 7];
    all[0] = ha;
    all[1] = hb;
    all[2..2 + board.len()].copy_from_slice(board);
    validate_unique_cards(&all[..2 + board.len()])?;

    ensure_init();
    let eq = unsafe { eq_hero_equity_r4s(board.as_ptr(), board.len() as i32, ha, hb, w_combo.as_ptr()) };
    Ok(eq)
}

// ---- `pd_model::Card` convenience wrappers (Card uses R4S encoding natively) ----

/// Evaluate 5..=7 `pd_model::Card`s directly using `eq_eval_r4s`.
#[inline]
pub fn eval_cards(cards: &[Card]) -> u32 {
    if cards.len() < 5 || cards.len() > 7 {
        return 0;
    }
    let mut raw = [0u8; 7];
    for (i, &c) in cards.iter().enumerate() {
        raw[i] = c.0;
    }
    eval_r4s(&raw[..cards.len()])
}

/// Exact HU equity using `pd_model::Card` (converts to W7 for C11 incremental enumerator).
pub fn equity_exact_hu(
    h1: [Card; 2],
    h2: [Card; 2],
    board: &[Card],
) -> Result<EqResult, EquityError> {
    if board.len() > 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    let mut bw7 = [0u8; 5];
    for (i, &c) in board.iter().enumerate() {
        bw7[i] = c.to_w7();
    }
    equity_exact_w7(
        h1[0].to_w7(),
        h1[1].to_w7(),
        h2[0].to_w7(),
        h2[1].to_w7(),
        &bw7[..board.len()],
    )
}

/// Deterministic MC HU equity using `pd_model::Card`.
pub fn equity_mc_hu(
    h1: [Card; 2],
    h2: [Card; 2],
    board: &[Card],
    iters: i32,
    seed: u32,
) -> Result<EqResult, EquityError> {
    if board.len() > 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    let mut bw7 = [0u8; 5];
    for (i, &c) in board.iter().enumerate() {
        bw7[i] = c.to_w7();
    }
    equity_mc_w7(
        h1[0].to_w7(),
        h1[1].to_w7(),
        h2[0].to_w7(),
        h2[1].to_w7(),
        &bw7[..board.len()],
        iters,
        seed,
    )
}

/// Compute `EqBoardInfo` from `pd_model::Card` slice.
pub fn board_info_cards(board: &[Card]) -> Result<EqBoardInfo, EquityError> {
    if board.len() < 3 || board.len() > 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    let mut raw = [0u8; 5];
    for (i, &c) in board.iter().enumerate() {
        raw[i] = c.0;
    }
    board_info_r4s(&raw[..board.len()])
}

/// Compute `hero_equity_r4s` from `pd_model::Card`s.
pub fn hero_equity_cards(
    board: &[Card],
    hero: [Card; 2],
    w_combo: &[f64; EQ_NUM_COMBOS],
) -> Result<f64, EquityError> {
    if board.len() < 3 || board.len() > 5 {
        return Err(EquityError::InvalidBoardLength(board.len()));
    }
    let mut raw = [0u8; 5];
    for (i, &c) in board.iter().enumerate() {
        raw[i] = c.0;
    }
    hero_equity_r4s(&raw[..board.len()], hero[0].0, hero[1].0, w_combo)
}
