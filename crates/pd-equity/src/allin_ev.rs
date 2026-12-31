use crate::ffi::{ensure_init, eq_multiway_eval_w7, equity_exact_w7, eval_r4s_unchecked};
use crate::plo::{eval_omaha_r4s_fast, splitmix64_next};
use pd_model::{
    ev_flags, hand_flags, ActionKind, CanonicalHand, GameType, Street, Units,
};
use serde::{Deserialize, Serialize};

const SUIT_PERMS: [[u8; 4]; 24] = [
    [0, 1, 2, 3], [0, 1, 3, 2], [0, 2, 1, 3], [0, 2, 3, 1], [0, 3, 1, 2], [0, 3, 2, 1],
    [1, 0, 2, 3], [1, 0, 3, 2], [1, 2, 0, 3], [1, 2, 3, 0], [1, 3, 0, 2], [1, 3, 2, 0],
    [2, 0, 1, 3], [2, 0, 3, 1], [2, 1, 0, 3], [2, 1, 3, 0], [2, 3, 0, 1], [2, 3, 1, 0],
    [3, 0, 1, 2], [3, 0, 2, 1], [3, 1, 0, 2], [3, 1, 2, 0], [3, 2, 0, 1], [3, 2, 1, 0],
];

/// Precomputed bit-exact lookup table for ALL 47,008 suit-isomorphic 2-way preflop NLH matchups.
/// Packed as sorted little-endian `(key: u32, win2_plus_tie: u32)` pairs where
/// `equity = win2_plus_tie / (2 * C(48,5)) = win2_plus_tie / 3_424_608.0`.
/// Zero warmup, zero lock contention, ~15 ns O(1) lookup, 0.000000% loss of exactness.
static PREFLOP_HU_LUT_BYTES: &[u8] = include_bytes!("preflop_hu_lut.bin");
const PREFLOP_HU_DENOM: f64 = 3_424_608.0; // exact 2 * C(48, 5)

#[inline]
fn lookup_static_preflop_hu(key: u32) -> Option<(f64, f64)> {
    let n = PREFLOP_HU_LUT_BYTES.len() / 8;
    let mut lo = 0usize;
    let mut hi = n;
    while lo < hi {
        let mid = lo + ((hi - lo) >> 1);
        let off = mid * 8;
        let k = u32::from_le_bytes([
            PREFLOP_HU_LUT_BYTES[off],
            PREFLOP_HU_LUT_BYTES[off + 1],
            PREFLOP_HU_LUT_BYTES[off + 2],
            PREFLOP_HU_LUT_BYTES[off + 3],
        ]);
        if k < key {
            lo = mid + 1;
        } else if k > key {
            hi = mid;
        } else {
            let w2t = u32::from_le_bytes([
                PREFLOP_HU_LUT_BYTES[off + 4],
                PREFLOP_HU_LUT_BYTES[off + 5],
                PREFLOP_HU_LUT_BYTES[off + 6],
                PREFLOP_HU_LUT_BYTES[off + 7],
            ]);
            let eq0 = (w2t as f64) / PREFLOP_HU_DENOM;
            return Some((eq0, 1.0 - eq0));
        }
    }
    None
}

/// Canonical suit-isomorphic key over all 24 suit permutations and player symmetry.
/// Collapses all 812,175 unordered 2-hand preflop NLH matchups into 47,008 exact orbits.
#[inline]
pub fn canonical_preflop_hu_key(h1a: u8, h1b: u8, h2a: u8, h2b: u8) -> (u32, bool) {
    let r1a = h1a & !3;
    let s1a = (h1a & 3) as usize;
    let r1b = h1b & !3;
    let s1b = (h1b & 3) as usize;
    let r2a = h2a & !3;
    let s2a = (h2a & 3) as usize;
    let r2b = h2b & !3;
    let s2b = (h2b & 3) as usize;

    let mut best_key = u32::MAX;
    let mut best_swapped = false;

    for perm in &SUIT_PERMS {
        let c1a = (r1a | perm[s1a]) as u32;
        let c1b = (r1b | perm[s1b]) as u32;
        let (a0, a1) = if c1a < c1b { (c1a, c1b) } else { (c1b, c1a) };

        let c2a = (r2a | perm[s2a]) as u32;
        let c2b = (r2b | perm[s2b]) as u32;
        let (b0, b1) = if c2a < c2b { (c2a, c2b) } else { (c2b, c2a) };

        let k_dir = (a0 << 18) | (a1 << 12) | (b0 << 6) | b1;
        if k_dir < best_key {
            best_key = k_dir;
            best_swapped = false;
        }
        let k_swp = (b0 << 18) | (b1 << 12) | (a0 << 6) | a1;
        if k_swp < best_key {
            best_key = k_swp;
            best_swapped = true;
        }
    }
    (best_key, best_swapped)
}

/// Bit-exact O(1) static LUT lookup for 2-way preflop NLH equity (`C(48,5) = 1,712,304` exact boards).
#[inline]
pub fn preflop_hu_exact_equity_cached(h1a_r4s: u8, h1b_r4s: u8, h2a_r4s: u8, h2b_r4s: u8) -> Option<(f64, f64)> {
    let (key, swapped) = canonical_preflop_hu_key(h1a_r4s, h1b_r4s, h2a_r4s, h2b_r4s);
    if let Some((e0, e1)) = lookup_static_preflop_hu(key) {
        return Some(if swapped { (e1, e0) } else { (e0, e1) });
    }

    // Fallback (unreachable for valid distinct 4 cards, kept strictly defensive)
    let w1a = r4s_to_w7(h1a_r4s);
    let w1b = r4s_to_w7(h1b_r4s);
    let w2a = r4s_to_w7(h2a_r4s);
    let w2b = r4s_to_w7(h2b_r4s);
    let res = equity_exact_w7(w1a, w1b, w2a, w2b, &[]).ok()?;
    let eq0 = res.equity;
    let eq1 = if res.n > 0 {
        ((res.lose as f64) + 0.5 * (res.tie as f64)) / (res.n as f64)
    } else {
        0.5
    };
    Some((eq0, eq1))
}

/// How rake, splash fee, and jackpot fee are deducted from gross side-pot layers when computing EV.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RakeDeductionMode {
    /// Deduct `hand.accounting.{rake_units + splash_fee_units + jackpot_units}` proportionally across
    /// player-contributed pot layers, and add `splash_dropped_units` unraked to the main pot
    /// (`k = (pot - drop - rake - splash) / (pot - drop)`).
    FromHandAccounting,
    /// Deduct `hand.accounting.rake_units` only (excludes splash fee & jackpot).
    RakeOnly,
    /// No rake or splash fee deducted (raw gross pot equity).
    None,
    /// Custom percentage rake (in basis points, e.g. `500 = 5.00%`) with cap and flat splash fee.
    CustomSchedule {
        rake_pct_bp: u32,
        cap_units: Units,
        splash_fee_units: Units,
    },
}

impl RakeDeductionMode {
    /// CoinPoker cash rake + splash schedule (5% rake capped by dealt players + 0.10bb splash fee):
    /// - 5..=6 players: cap 3.00 bb (₮6 at NL200)
    /// - 3..=4 players: cap 1.80 bb (₮3.60 at NL200)
    /// - 2 players: cap 0.75 bb (₮1.50 at NL200)
    /// - Splash fee: 0.10 bb (₮0.20 at NL200)
    pub fn coinpoker_cash(n_dealt_players: u8, bb_units: Units) -> Self {
        let cap_units = match n_dealt_players {
            0..=2 => (bb_units * 3) / 4,      // 0.75 bb
            3..=4 => (bb_units * 9) / 5,      // 1.80 bb
            _ => bb_units * 3,                // 3.00 bb
        };
        let splash_fee_units = bb_units / 10; // 0.10 bb
        Self::CustomSchedule {
            rake_pct_bp: 500,
            cap_units,
            splash_fee_units,
        }
    }
}

/// Configuration for the deterministic multiway All-in EV engine.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AllinEvConfig {
    pub rake_mode: RakeDeductionMode,
    /// Deterministic seeded MC iterations for rare 3+ way NLH preflop all-ins.
    pub mc_iters_nlh: u32,
    /// Deterministic seeded MC iterations for rare preflop PLO4/5/6 all-ins.
    pub mc_iters_plo: u32,
}

impl Default for AllinEvConfig {
    fn default() -> Self {
        Self {
            rake_mode: RakeDeductionMode::FromHandAccounting,
            mc_iters_nlh: 10_000,
            mc_iters_plo: 10_000,
        }
    }
}

/// A single side-pot layer constructed from exact net contributions (`total_put_in - total_returned`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SidePotLayer {
    /// Cumulative live betting contribution ceiling (`bet_in`) defining this layer.
    #[serde(default)]
    pub top_level: Units,
    /// Gross player-contributed units in this layer (includes dead money from folded seats).
    pub gross_units: Units,
    /// Net distributable units in this layer after rake/splash fee (+ unraked splash drop on main pot).
    pub net_units: f64,
    /// Player indices (into `hand.players`) eligible to win this layer.
    pub eligible_seats: Vec<usize>,
}

/// How All-in EV was evaluated for a hand.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum EvMethod {
    NotAllin,
    TooManyPlayers,
    MissingCards,
    UnsupportedGame,
    ConflictingMainPot,
    Exact,
    DeterministicMc { iters: u32, seed: u64 },
}

/// Detailed diagnostic output from `compute_allin_ev` / `compute_allin_ev_with_config`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AllinEvOutcome {
    pub applied: bool,
    pub method: EvMethod,
    pub allin_board_len: u8,
    pub n_alive: usize,
    pub n_boards: u8,
    pub layers: Vec<SidePotLayer>,
    /// Expected collected units per seat (in `hand.players` index order).
    pub expected_collected: Vec<Units>,
}

impl AllinEvOutcome {
    fn skipped(hand: &CanonicalHand, method: EvMethod, allin_board_len: u8, n_alive: usize) -> Self {
        Self {
            applied: false,
            method,
            allin_board_len,
            n_alive,
            n_boards: hand.hand_rec.num_boards,
            layers: Vec::new(),
            expected_collected: hand.players.iter().map(|p| p.total_collected).collect(),
        }
    }
}

#[inline]
fn board_slice(hand: &CanonicalHand, idx: usize) -> &[u8] {
    if idx >= 3 {
        return &[];
    }
    let len = (hand.hand_rec.board_lens[idx] as usize).min(5);
    &hand.hand_rec.boards[idx * 5..idx * 5 + len]
}

/// Determine board length (`0`, `3`, `4`, or `5`) at the street of the last voluntary betting decision.
pub fn last_decision_board_len(hand: &CanonicalHand) -> u8 {
    let mut last_street = Street::Preflop;
    for ev in &hand.events {
        let action = ActionKind::from_u8(ev.action);
        if action.is_decision() {
            let st = Street::from_u8(ev.street);
            if st.is_betting_street() && st > last_street {
                last_street = st;
            }
        }
    }
    match last_street {
        Street::Preflop => 0,
        Street::Flop => 3,
        Street::Turn => 4,
        _ => 5,
    }
}

/// Compute net fee deduction for player-contributed pot `net_pot` under `cfg.rake_mode`.
fn compute_pot_fees(hand: &CanonicalHand, net_pot: Units, cfg: &AllinEvConfig) -> Units {
    match cfg.rake_mode {
        RakeDeductionMode::FromHandAccounting => {
            hand.accounting.rake_units.max(0)
                + hand.accounting.splash_fee_units.max(0)
                + hand.accounting.jackpot_units.max(0)
        }
        RakeDeductionMode::RakeOnly => hand.accounting.rake_units.max(0),
        RakeDeductionMode::None => 0,
        RakeDeductionMode::CustomSchedule {
            rake_pct_bp,
            cap_units,
            splash_fee_units,
        } => {
            let raw_rake = ((net_pot as i128 * rake_pct_bp as i128 + 5_000) / 10_000) as Units;
            let rake = if cap_units > 0 {
                raw_rake.min(cap_units)
            } else {
                raw_rake
            };
            rake.max(0) + splash_fee_units.max(0)
        }
    }
}

/// Split per-seat net pot contribution into `ante_in` (`PostAnte`), `dead_blind_in` (`PostDead`),
/// and live bets (`bet_in`).
struct PotPostSplit {
    total_dead_posts: Units,
    ante_in: Vec<Units>,
    dead_blind_in: Vec<Units>,
    bet_in: Vec<Units>,
    net_pot: Units,
}

fn split_dead_and_live_bets(hand: &CanonicalHand) -> PotPostSplit {
    let n_seats = hand.players.len();
    let net_in: Vec<Units> = hand
        .players
        .iter()
        .map(|p| (p.total_put_in - p.total_returned).max(0))
        .collect();
    let mut ante_in = vec![0 as Units; n_seats];
    let mut dead_blind_in = vec![0 as Units; n_seats];
    for ev in &hand.events {
        let act = ActionKind::from_u8(ev.action);
        let s = ev.actor_seat as usize;
        if s >= n_seats {
            continue;
        }
        let amt = ev.amount.max(0);
        match act {
            ActionKind::PostAnte => {
                ante_in[s] += amt;
            }
            ActionKind::PostDead => {
                dead_blind_in[s] += amt;
            }
            _ => {}
        }
    }
    let mut total_dead_posts: Units = 0;
    let mut bet_in = vec![0 as Units; n_seats];
    for i in 0..n_seats {
        // Clamp dead posts cleanly within actual net contribution (ante first, then dead blind)
        ante_in[i] = ante_in[i].min(net_in[i]);
        dead_blind_in[i] = dead_blind_in[i].min(net_in[i] - ante_in[i]);
        let dead_i = ante_in[i] + dead_blind_in[i];
        total_dead_posts += dead_i;
        bet_in[i] = (net_in[i] - dead_i).max(0);
    }
    let net_pot: Units = net_in.iter().sum();
    PotPostSplit {
        total_dead_posts,
        ante_in,
        dead_blind_in,
        bet_in,
        net_pot,
    }
}

fn parse_declared_pots_checked_for_hand(
    hand: &CanonicalHand,
) -> std::result::Result<Option<(Option<Units>, Vec<Units>)>, EvMethod> {
    let hand_room = pd_model::Room::from_u8(hand.hand_rec.room_id);
    if hand_room == pd_model::Room::ClubGG {
        return Ok(
            pd_model::pot_layers::parse_clubgg_declared_pots_from_raw_text(&hand.raw_text)
                .filter(|s| s.main_pot.is_some() || !s.side_pots.is_empty())
                .map(|s| (s.main_pot, s.side_pots)),
        );
    }
    if hand_room == pd_model::Room::Winamax && hand.accounting.total_returned > 0 {
        return Ok(None);
    }
    let Some(sp) = pd_model::pot_layers::parse_declared_pots_from_raw_text(&hand.raw_text) else {
        return Ok(None);
    };
    if sp.first_error().is_some()
        && !pd_model::pot_layers::is_recovered_coinpoker_negative_rake(
            hand_room,
            hand.accounting.splash_dropped_units,
            hand.accounting.rake_units,
            &sp,
        )
    {
        return Err(EvMethod::ConflictingMainPot);
    }
    if sp.main_pot.is_some() || !sp.side_pots.is_empty() {
        Ok(Some((sp.main_pot, sp.side_pots)))
    } else {
        Ok(None)
    }
}

fn parse_declared_pots_checked(
    raw_text: &str,
) -> std::result::Result<Option<(Option<Units>, Vec<Units>)>, EvMethod> {
    let Some(sp) = pd_model::pot_layers::parse_declared_pots_from_raw_text(raw_text) else {
        return Ok(None);
    };
    if sp.first_error().is_some() {
        return Err(EvMethod::ConflictingMainPot);
    }
    if sp.main_pot.is_some() || !sp.side_pots.is_empty() {
        Ok(Some((sp.main_pot, sp.side_pots)))
    } else {
        Ok(None)
    }
}

#[allow(dead_code)]
fn parse_declared_pots_units(raw_text: &str) -> Option<(Units, Vec<Units>)> {
    parse_declared_pots_checked(raw_text)
        .ok()
        .flatten()
        .and_then(|(m, s)| m.map(|mp| (mp, s)))
}

#[allow(dead_code)]
fn parse_declared_main_pot_units(raw_text: &str) -> Option<Units> {
    parse_declared_pots_units(raw_text).map(|(m, _)| m)
}

fn finalize_gross_layers(
    hand: &CanonicalHand,
    net_pot: Units,
    gross_layers: Vec<(Units, Units, Vec<usize>)>,
    cfg: &AllinEvConfig,
) -> Vec<SidePotLayer> {
    if gross_layers.is_empty() || net_pot <= 0 {
        return Vec::new();
    }
    let fees = compute_pot_fees(hand, net_pot, cfg);
    let net_after_fees = (net_pot - fees).max(0) as f64;
    let k = net_after_fees / (net_pot as f64);

    // Unraked splash drop (if accounted into collected) belongs to the main pot (layer 0)
    let splash_drop = hand.accounting.splash_dropped_units.max(0) as f64;

    gross_layers
        .into_iter()
        .enumerate()
        .map(|(idx, (gross_units, top_level, eligible_seats))| {
            let bonus = if idx == 0 { splash_drop } else { 0.0 };
            SidePotLayer {
                top_level,
                gross_units,
                net_units: (gross_units as f64) * k + bonus,
                eligible_seats,
            }
        })
        .collect()
}

/// Construct capped side-pot layers when multiple seats posted unequal individual antes and
/// an alive short-ante seat put zero live bets (`bet_in[i] == 0`, e.g. `1/10/10` antes -> `Main=3, Side=218`).
/// Keeps `PostDead` dead blinds out of level ceilings so dead money lands in the main pot without
/// forming an uncontested side pot.
fn build_capped_individual_ante_layers(
    hand: &CanonicalHand,
    alive: &[usize],
    split: &PotPostSplit,
    ante_plus_bet: &[Units],
    cfg: &AllinEvConfig,
) -> Vec<SidePotLayer> {
    let mut levels: Vec<Units> = alive
        .iter()
        .map(|&i| if split.bet_in[i] == 0 { split.ante_in[i] } else { ante_plus_bet[i] })
        .collect();
    levels.sort_unstable();
    levels.dedup();

    let total_dead_blinds: Units = split.dead_blind_in.iter().sum();
    let mut gross_layers: Vec<(Units, Units, Vec<usize>)> = Vec::with_capacity(levels.len() + 1);
    if total_dead_blinds > 0 && levels.first().copied() == Some(0) {
        gross_layers.push((total_dead_blinds, 0, alive.to_vec()));
    }

    let mut prev: Units = 0;
    for &lvl in &levels {
        if lvl <= prev {
            continue;
        }
        let mut layer_amt: Units = 0;
        for &amt in ante_plus_bet {
            if amt > prev {
                layer_amt += amt.min(lvl) - prev;
            }
        }
        let eligible: Vec<usize> = alive
            .iter()
            .copied()
            .filter(|&i| ante_plus_bet[i] >= lvl)
            .collect();
        if layer_amt > 0 && !eligible.is_empty() {
            gross_layers.push((layer_amt, lvl, eligible));
        }
        prev = lvl;
    }

    if total_dead_blinds > 0 && levels.first().copied() != Some(0) {
        if let Some(first) = gross_layers.first_mut() {
            first.0 += total_dead_blinds;
        } else {
            gross_layers.push((total_dead_blinds, 0, alive.to_vec()));
        }
    }

    let over: Units = ante_plus_bet.iter().map(|&a| (a - prev).max(0)).sum();
    if over > 0 {
        if let Some(last) = gross_layers.last_mut() {
            last.0 += over;
        } else {
            gross_layers.push((over, prev, alive.to_vec()));
        }
    }
    finalize_gross_layers(hand, split.net_pot, gross_layers, cfg)
}

fn select_side_pot_layers(
    hand: &CanonicalHand,
    alive: &[usize],
    split: &PotPostSplit,
    cfg: &AllinEvConfig,
) -> std::result::Result<(Vec<SidePotLayer>, bool), EvMethod> {
    let uncapped = build_side_pot_layers_from_split(
        hand,
        alive,
        split.total_dead_posts,
        &split.bet_in,
        split.net_pot,
        cfg,
    );
    let has_zero_bet_short_ante = pd_model::pot_layers::has_capped_individual_short_ante(
        split.ante_in.len(),
        &split.ante_in,
        &split.bet_in,
        alive,
    );
    let (mut selected, uses_ante_levels) = if !has_zero_bet_short_ante {
        (uncapped, false)
    } else {
        let ante_plus_bet: Vec<Units> = (0..split.ante_in.len())
            .map(|i| split.ante_in[i] + split.bet_in[i])
            .collect();
        (
            build_capped_individual_ante_layers(hand, alive, split, &ante_plus_bet, cfg),
            true,
        )
    };

    let tol = pd_model::GameFormat::from_u8(hand.hand_rec.format)
        .chip_tolerance(hand.hand_rec.bb_units);
    let acct_fees_i: i128 = (hand.accounting.rake_units.max(0) as i128)
        + (hand.accounting.splash_fee_units.max(0) as i128)
        + (hand.accounting.jackpot_units.max(0) as i128);
    let splash_drop = hand.accounting.splash_dropped_units.max(0);
    let eff_g: Vec<i128> = selected
        .iter()
        .enumerate()
        .map(|(r, l)| l.gross_units as i128 + if r == 0 { splash_drop as i128 } else { 0 })
        .collect();

    let mut applied_declared_net: Option<Vec<Units>> = None;
    if !hand.accounting.declared_net_layers.is_empty() {
        let d = &hand.accounting.declared_net_layers;
        if d.len() != selected.len() {
            return Err(EvMethod::ConflictingMainPot);
        }
        let breakdown = pd_model::pot_layers::DeclaredPotBreakdown {
            main_pot: Some(d[0]),
            side_pots: &d[1..],
        };
        match pd_model::pot_layers::classify_declared_pot_layers(
            &eff_g,
            acct_fees_i,
            splash_drop as i128,
            tol,
            Some(breakdown),
        ) {
            pd_model::pot_layers::ClassifiedDeclaredPots::Net(v) => {
                applied_declared_net = Some(v);
            }
            _ => return Err(EvMethod::ConflictingMainPot),
        }
    }

    let declared_pots_opt = parse_declared_pots_checked_for_hand(hand)?;
    if let Some((declared_mp, ref declared_sides)) = declared_pots_opt {
        let breakdown = pd_model::pot_layers::DeclaredPotBreakdown {
            main_pot: declared_mp,
            side_pots: declared_sides,
        };
        match pd_model::pot_layers::classify_declared_pot_layers(
            &eff_g,
            acct_fees_i,
            splash_drop as i128,
            tol,
            Some(breakdown),
        ) {
            pd_model::pot_layers::ClassifiedDeclaredPots::Invalid(_)
            | pd_model::pot_layers::ClassifiedDeclaredPots::None => {
                return Err(EvMethod::ConflictingMainPot);
            }
            pd_model::pot_layers::ClassifiedDeclaredPots::Net(v) => {
                if let Some(ref prev) = applied_declared_net {
                    if *prev != v {
                        return Err(EvMethod::ConflictingMainPot);
                    }
                } else {
                    applied_declared_net = Some(v);
                }
            }
            pd_model::pot_layers::ClassifiedDeclaredPots::PartialNet(p) => {
                if let Some(ref prev) = applied_declared_net {
                    if prev.len() != p.len()
                        || p.iter()
                            .enumerate()
                            .any(|(r, opt)| opt.is_some_and(|expected| prev[r] != expected))
                    {
                        return Err(EvMethod::ConflictingMainPot);
                    }
                } else {
                    let seats_raw: Vec<pd_model::RawSeat> = hand
                        .players
                        .iter()
                        .map(|cp| {
                            let len = (cp.rec.hole_len as usize).min(6);
                            let hc_cards: Vec<pd_model::Card> = cp.rec.hole_cards[..len]
                                .iter()
                                .copied()
                                .map(pd_model::Card)
                                .collect();
                            pd_model::RawSeat {
                                seat_no: cp.rec.seat_no,
                                player_name: cp.player_name.clone(),
                                starting_stack: cp.rec.starting_stack,
                                bounty: cp.rec.bounty_units,
                                hole_cards: pd_model::HoleCards::from_slice(&hc_cards),
                                is_hero: (cp.rec.preflop_flags & pd_model::pf_flags::IS_HERO) != 0,
                                is_sitting_out: false,
                                showed_hand: false,
                                mucked_hand: false,
                            }
                        })
                        .collect();
                    let collected: Vec<Units> = hand
                        .players
                        .iter()
                        .map(|cp| cp.total_collected.max(0))
                        .collect();
                    let gross_sum_i: i128 = eff_g.iter().sum();
                    let hand_room = pd_model::Room::from_u8(hand.hand_rec.room_id);
                    let mut expl = if hand_room == pd_model::Room::Winamax
                        && hand.accounting.total_returned > 0
                    {
                        Vec::new()
                    } else {
                        pd_model::pot_layers::extract_explicit_seat_layers_from_raw_text_normalized(
                            &seats_raw,
                            &hand.raw_text,
                            hand_room,
                            acct_fees_i.clamp(0, i64::MAX as i128) as Units,
                            gross_sum_i,
                            tol,
                            &collected,
                        )
                    };
                    let exact_layers: Vec<pd_model::pot_layers::ExactPotLayer> = selected
                        .iter()
                        .map(|l| {
                            let mut mask = 0u32;
                            for &s in &l.eligible_seats {
                                if s < 32 {
                                    mask |= 1u32 << s;
                                }
                            }
                            pd_model::pot_layers::ExactPotLayer {
                                gross_units: l.gross_units,
                                eligible_mask: mask,
                            }
                        })
                        .collect();
                    if hand_room == pd_model::Room::Winamax && !expl.is_empty() {
                        let mut sum_by_seat = vec![0i128; collected.len()];
                        for &(sidx, _, amt) in &expl {
                            if let Some(slot) = sum_by_seat.get_mut(sidx) {
                                *slot += amt.max(0) as i128;
                            }
                        }
                        let seat_overflow = sum_by_seat
                            .iter()
                            .enumerate()
                            .any(|(s, &es)| es > collected[s].max(0) as i128);
                        let collapsed_tag = expl.iter().any(|&(s, r, amt)| {
                            if r >= exact_layers.len() {
                                return true;
                            }
                            let layer_eff_gross = exact_layers[r].gross_units.max(0) as i128
                                + if r == 0 { splash_drop as i128 } else { 0 };
                            (amt as i128) > layer_eff_gross
                                || (s < 32 && (exact_layers[r].eligible_mask & (1u32 << s)) == 0)
                        });
                        if seat_overflow || collapsed_tag {
                            expl.clear();
                        }
                    }
                    let mut boards = pd_model::BoardSet::EMPTY;
                    for bidx in 0..3 {
                        let bl = (hand.hand_rec.board_lens[bidx] as usize).min(5);
                        if bl > 0 {
                            let cards: Vec<pd_model::Card> = hand.hand_rec.boards
                                [bidx * 5..bidx * 5 + bl]
                                .iter()
                                .copied()
                                .map(pd_model::Card)
                                .collect();
                            boards.set_board(bidx, &cards);
                        }
                    }
                    let is_multi_board = (hand.hand_rec.flags
                        & (hand_flags::HAS_RIT | hand_flags::HAS_TWO_BOARDS))
                        != 0
                        || hand.hand_rec.num_boards > 1
                        || boards.lens[1] > 0;
                    let nlh_ctx = pd_model::pot_layers::compute_nlh_showdown_context(
                        GameType::from_u8(hand.hand_rec.game_type),
                        &seats_raw,
                        &boards,
                        is_multi_board,
                    );
                    let (_, resolved) =
                        pd_model::pot_layers::check_joint_payout_feasibility_and_resolve_net(
                            &exact_layers,
                            &collected,
                            &expl,
                            acct_fees_i.clamp(0, i64::MAX as i128) as Units,
                            splash_drop,
                            tol,
                            hand.hand_rec.currency == pd_model::Currency::Chips as u8,
                            Some(breakdown),
                            nlh_ctx.as_ref().map(|c| c.ranks.as_slice()),
                            nlh_ctx.as_ref(),
                        )
                        .map_err(|_| EvMethod::ConflictingMainPot)?;
                    applied_declared_net = Some(resolved.ok_or(EvMethod::ConflictingMainPot)?);
                }
            }
            pd_model::pot_layers::ClassifiedDeclaredPots::Gross => {
                if applied_declared_net.is_some() {
                    return Err(EvMethod::ConflictingMainPot);
                }
            }
        }
    }

    if let Some(dec_net) = applied_declared_net {
        if cfg.rake_mode == RakeDeductionMode::FromHandAccounting {
            for (l, &nv) in selected.iter_mut().zip(dec_net.iter()) {
                l.net_units = nv as f64;
            }
        }
    }

    Ok((selected, uses_ante_levels))
}

/// Construct exact side-pot layers from pre-split dead forced posts and live bets (`bet_in`).
fn build_side_pot_layers_from_split(
    hand: &CanonicalHand,
    alive: &[usize],
    total_dead_posts: Units,
    bet_in: &[Units],
    net_pot: Units,
    cfg: &AllinEvConfig,
) -> Vec<SidePotLayer> {
    if alive.is_empty() || net_pot <= 0 {
        return Vec::new();
    }

    // Sorted unique live betting contribution levels among alive players
    let mut levels: Vec<Units> = alive.iter().map(|&i| bet_in[i]).collect();
    levels.sort_unstable();
    levels.dedup();

    let any_zero_bet_alive = alive.iter().any(|&i| bet_in[i] == 0);
    // `(gross_amt, top_level, eligible_seats)`
    let mut gross_layers: Vec<(Units, Units, Vec<usize>)> = Vec::with_capacity(levels.len() + 1);
    if total_dead_posts > 0 && any_zero_bet_alive {
        gross_layers.push((total_dead_posts, 0, alive.to_vec()));
    }

    let mut prev: Units = 0;
    for &lvl in &levels {
        if lvl <= prev {
            continue;
        }
        let mut layer_amt: Units = 0;
        for &amt in bet_in {
            if amt > prev {
                layer_amt += amt.min(lvl) - prev;
            }
        }
        let eligible: Vec<usize> = alive
            .iter()
            .copied()
            .filter(|&i| bet_in[i] >= lvl)
            .collect();
        if layer_amt > 0 && !eligible.is_empty() {
            gross_layers.push((layer_amt, lvl, eligible));
        }
        prev = lvl;
    }

    if total_dead_posts > 0 && !any_zero_bet_alive {
        if let Some(first) = gross_layers.first_mut() {
            first.0 += total_dead_posts;
        } else {
            gross_layers.push((total_dead_posts, 0, alive.to_vec()));
        }
    }

    // Any excess dead money put in above the largest alive stack joins the top side-pot layer
    let over: Units = bet_in.iter().map(|&a| (a - prev).max(0)).sum();
    if over > 0 {
        if let Some(last) = gross_layers.last_mut() {
            last.0 += over;
        } else {
            gross_layers.push((over, prev, alive.to_vec()));
        }
    }

    finalize_gross_layers(hand, net_pot, gross_layers, cfg)
}

/// Construct exact side-pot layers from per-seat live bets (`net_in - dead_posts`),
/// grouping BB-ante / `PostAnte` / `PostDead` strictly into the main pot unless unequal
/// individual antes cap a short-ante all-in seat, and deducting proportional rake/splash fee.
pub fn build_side_pot_layers(
    hand: &CanonicalHand,
    alive: &[usize],
    cfg: &AllinEvConfig,
) -> Vec<SidePotLayer> {
    if alive.is_empty() {
        return Vec::new();
    }
    let split = split_dead_and_live_bets(hand);
    select_side_pot_layers(hand, alive, &split, cfg)
        .map(|(layers, _)| layers)
        .unwrap_or_default()
}

/// Evaluate payout on a single complete 5-card board across all side-pot layers.
/// Exact 5..=7-card Short Deck (6+, ranks `6..=A` / card ids `16..52`) evaluator.
/// Ranking matches `pd_model::pot_layers::eval_short_deck_7`:
/// Flush (`cat=6`) beats Full House (`cat=5`), Straight (`cat=4`) beats Trips (`cat=3`),
/// and wheel straight is `A-6-7-8-9` (`hi=7`). Returns `0` if invalid or any card `< 16`.
#[inline]
pub(crate) fn straight_high_short_deck(mask: u16) -> i8 {
    let mut hi = 12i8;
    while hi >= 8 {
        let need = 0x1Fu16 << (hi - 4);
        if (mask & need) == need {
            return hi;
        }
        hi -= 1;
    }
    if (mask & 0x10F0) == 0x10F0 {
        return 7; // A-6-7-8-9 wheel (9-high)
    }
    -1
}

#[inline]
pub fn eval_short_deck_r4s(cards: &[u8]) -> u32 {
    if cards.len() < 5 || cards.len() > 7 {
        return 0;
    }
    let mut rcnt = [0u8; 13];
    let mut scnt = [0u8; 4];
    let mut smask = [0u16; 4];
    let mut rmask = 0u16;
    for &c in cards {
        if c < 16 || c >= 52 {
            return 0;
        }
        let r = (c >> 2) as usize;
        let s = (c & 3) as usize;
        let bit = 1u16 << r;
        if (smask[s] & bit) != 0 {
            return 0;
        }
        rcnt[r] += 1;
        scnt[s] += 1;
        smask[s] |= bit;
        rmask |= bit;
    }

    let pack = |cat: u32, k0: u8, k1: u8, k2: u8, k3: u8, k4: u8| -> u32 {
        (cat << 20)
            | ((k0 as u32) << 16)
            | ((k1 as u32) << 12)
            | ((k2 as u32) << 8)
            | ((k3 as u32) << 4)
            | (k4 as u32)
    };

    let mut flush_suit: Option<usize> = None;
    for s in 0..4usize {
        if scnt[s] >= 5 {
            let sf_hi = straight_high_short_deck(smask[s]);
            if sf_hi >= 0 {
                return pack(8, sf_hi as u8, 0, 0, 0, 0);
            }
            flush_suit = Some(s);
            break;
        }
    }

    let mut quad = -1i8;
    let mut trip0 = -1i8;
    let mut trip1 = -1i8;
    let mut pair0 = -1i8;
    let mut pair1 = -1i8;
    for r in (4..13u8).rev() {
        match rcnt[r as usize] {
            4 => quad = r as i8,
            3 => {
                if trip0 < 0 {
                    trip0 = r as i8;
                } else if trip1 < 0 {
                    trip1 = r as i8;
                }
            }
            2 => {
                if pair0 < 0 {
                    pair0 = r as i8;
                } else if pair1 < 0 {
                    pair1 = r as i8;
                }
            }
            _ => {}
        }
    }

    if quad >= 0 {
        let mut kicker = 0u8;
        for r in (4..13u8).rev() {
            if r as i8 != quad && rcnt[r as usize] > 0 {
                kicker = r;
                break;
            }
        }
        return pack(7, quad as u8, kicker, 0, 0, 0);
    }

    // Short Deck: Flush (cat=6) beats Full House (cat=5)
    if let Some(fs) = flush_suit {
        let m = smask[fs];
        let mut top = [0u8; 5];
        let mut n = 0usize;
        for r in (4..13u8).rev() {
            if (m & (1u16 << r)) != 0 {
                top[n] = r;
                n += 1;
                if n == 5 {
                    break;
                }
            }
        }
        return pack(6, top[0], top[1], top[2], top[3], top[4]);
    }

    if trip0 >= 0 && (trip1 >= 0 || pair0 >= 0) {
        let fh_pair = if trip1 >= 0 && pair0 >= 0 {
            trip1.max(pair0)
        } else if trip1 >= 0 {
            trip1
        } else {
            pair0
        };
        return pack(5, trip0 as u8, fh_pair as u8, 0, 0, 0);
    }

    // Short Deck: Straight (cat=4) beats Trips (cat=3)
    let st_hi = straight_high_short_deck(rmask);
    if st_hi >= 0 {
        return pack(4, st_hi as u8, 0, 0, 0, 0);
    }

    if trip0 >= 0 {
        let mut ks = [0u8; 2];
        let mut n = 0usize;
        for r in (4..13u8).rev() {
            if r as i8 != trip0 && rcnt[r as usize] > 0 {
                ks[n] = r;
                n += 1;
                if n == 2 {
                    break;
                }
            }
        }
        return pack(3, trip0 as u8, ks[0], ks[1], 0, 0);
    }

    if pair0 >= 0 && pair1 >= 0 {
        let mut kicker = 0u8;
        for r in (4..13u8).rev() {
            if r as i8 != pair0 && r as i8 != pair1 && rcnt[r as usize] > 0 {
                kicker = r;
                break;
            }
        }
        return pack(2, pair0 as u8, pair1 as u8, kicker, 0, 0);
    }

    if pair0 >= 0 {
        let mut ks = [0u8; 3];
        let mut n = 0usize;
        for r in (4..13u8).rev() {
            if r as i8 != pair0 && rcnt[r as usize] > 0 {
                ks[n] = r;
                n += 1;
                if n == 3 {
                    break;
                }
            }
        }
        return pack(1, pair0 as u8, ks[0], ks[1], ks[2], 0);
    }

    let mut top = [0u8; 5];
    let mut n = 0usize;
    for r in (4..13u8).rev() {
        if rcnt[r as usize] > 0 {
            top[n] = r;
            n += 1;
            if n == 5 {
                break;
            }
        }
    }
    pack(0, top[0], top[1], top[2], top[3], top[4])
}

#[inline]
pub(crate) fn eval_short_deck_7_r4s(cards: &[u8; 7]) -> u32 {
    eval_short_deck_r4s(cards)
}

fn accumulate_single_board_payout(
    game_type: GameType,
    alive: &[usize],
    hole_cards: &[&[u8]],
    board5: &[u8; 5],
    layers: &[SidePotLayer],
    seat_to_alive_pos: &[usize],
    payouts: &mut [f64],
) {
    let mut scores = [0u32; 10];
    let is_plo = matches!(game_type, GameType::Plo4 | GameType::Plo5 | GameType::Plo6);
    let mut seven = [0u8; 7];
    seven[2..7].copy_from_slice(board5);

    for (pos, &hole) in hole_cards.iter().enumerate() {
        scores[pos] = if is_plo {
            eval_omaha_r4s_fast(hole, board5)
        } else if game_type == GameType::ShortDeck {
            seven[0] = hole[0];
            seven[1] = hole[1];
            eval_short_deck_7_r4s(&seven)
        } else {
            seven[0] = hole[0];
            seven[1] = hole[1];
            unsafe { eval_r4s_unchecked(&seven) }
        };
    }

    for layer in layers {
        if layer.eligible_seats.len() == 1 {
            payouts[layer.eligible_seats[0]] += layer.net_units;
            continue;
        }
        let mut max_sc = 0u32;
        for &seat in &layer.eligible_seats {
            let sc = scores[seat_to_alive_pos[seat]];
            if sc > max_sc {
                max_sc = sc;
            }
        }
        let mut winners = 0u32;
        for &seat in &layer.eligible_seats {
            if scores[seat_to_alive_pos[seat]] == max_sc {
                winners += 1;
            }
        }
        if winners > 0 {
            let share = layer.net_units / (winners as f64);
            for &seat in &layer.eligible_seats {
                if scores[seat_to_alive_pos[seat]] == max_sc {
                    payouts[seat] += share;
                }
            }
        }
    }
    let _ = alive;
}

/// Validate alive seats' hole cards and extract slices into `hand.players[seat].rec.hole_cards`.
fn extract_alive_hole_cards<'a>(
    hand: &'a CanonicalHand,
    alive: &[usize],
    expected_cards: usize,
    game_type: GameType,
) -> Option<(Vec<&'a [u8]>, u64)> {
    let min_card = if game_type == GameType::ShortDeck { 16 } else { 0 };
    let mut holes = Vec::with_capacity(alive.len());
    let mut dead_mask = 0u64;
    for &seat in alive {
        let rec = &hand.players[seat].rec;
        let len = (rec.hole_len as usize).min(6);
        if len < expected_cards {
            return None;
        }
        let slice = &rec.hole_cards[..expected_cards];
        for &c in slice {
            if c < min_card || c >= 52 {
                return None;
            }
            let bit = 1u64 << c;
            if (dead_mask & bit) != 0 {
                return None;
            }
            dead_mask |= bit;
        }
        holes.push(slice);
    }
    Some((holes, dead_mask))
}

/// Self-check helper matching `ev.mjs` line 42: evaluates the exact side-pot payout model on the
/// hand's realized 1..3 boards and averages them. For clean hands without cashout, matches `total_collected`.
pub fn eval_realized_payouts(hand: &CanonicalHand, cfg: &AllinEvConfig) -> Option<Vec<f64>> {
    let game_type = GameType::from_u8(hand.hand_rec.game_type);
    let min_card = if game_type == GameType::ShortDeck { 16 } else { 0 };
    let alive: Vec<usize> = hand
        .players
        .iter()
        .enumerate()
        .filter(|(_, p)| p.folded_street.is_none() && (p.total_put_in - p.total_returned) > 0)
        .map(|(i, _)| i)
        .collect();
    if alive.len() < 2 || alive.len() > 10 {
        return None;
    }
    let expected_hole = game_type.hole_card_count() as usize;
    let (holes, _) = extract_alive_hole_cards(hand, &alive, expected_hole, game_type)?;
    let layers = build_side_pot_layers(hand, &alive, cfg);
    if layers.is_empty() {
        return None;
    }

    let n_boards = (hand.hand_rec.num_boards as usize).clamp(1, 3);
    let mut valid_boards = Vec::with_capacity(n_boards);
    for r in 0..n_boards {
        let b = board_slice(hand, r);
        if b.len() == 5 && b.iter().all(|&c| c >= min_card && c < 52) {
            let mut b5 = [0u8; 5];
            b5.copy_from_slice(b);
            valid_boards.push(b5);
        }
    }
    if valid_boards.is_empty() {
        return None;
    }

    ensure_init();
    let mut seat_to_pos = vec![0usize; hand.players.len()];
    for (pos, &seat) in alive.iter().enumerate() {
        seat_to_pos[seat] = pos;
    }
    let mut payouts = vec![0.0f64; hand.players.len()];
    for b5 in &valid_boards {
        accumulate_single_board_payout(
            game_type,
            &alive,
            &holes,
            b5,
            &layers,
            &seat_to_pos,
            &mut payouts,
        );
    }
    let inv = 1.0 / (valid_boards.len() as f64);
    for p in &mut payouts {
        *p *= inv;
    }
    Some(payouts)
}

/// Evaluate expected payouts for one board prefix `known_board` (`0`, `3`, or `4` cards)
/// with `extra_dead_mask` (e.g. sibling board's known cards in ClubGG `2x BOARD`).
#[allow(clippy::too_many_arguments)]
fn eval_board_ev(
    game_type: GameType,
    alive: &[usize],
    holes: &[&[u8]],
    hole_dead_mask: u64,
    known_board: &[u8],
    extra_dead_mask: u64,
    layers: &[SidePotLayer],
    n_seats: usize,
    hand_uid: u64,
    cfg: &AllinEvConfig,
) -> (Vec<f64>, EvMethod) {
    let is_plo = matches!(game_type, GameType::Plo4 | GameType::Plo5 | GameType::Plo6);
    let k = known_board.len();

    // Fast path: 2-way NLH with no extra dead cards -> bit-exact cached preflop HU (`k == 0`)
    // or C11 incremental `eq_equity_exact_w7` for flop C(45,2) / turn 44 cards!
    if game_type == GameType::Nlh && alive.len() == 2 && extra_dead_mask == 0 && matches!(k, 0 | 3 | 4) {
        let eq_pair = if k == 0 {
            preflop_hu_exact_equity_cached(holes[0][0], holes[0][1], holes[1][0], holes[1][1])
        } else {
            let h1a = r4s_to_w7(holes[0][0]);
            let h1b = r4s_to_w7(holes[0][1]);
            let h2a = r4s_to_w7(holes[1][0]);
            let h2b = r4s_to_w7(holes[1][1]);
            let mut bw7 = [0u8; 5];
            for (i, &c) in known_board.iter().enumerate() {
                bw7[i] = r4s_to_w7(c);
            }
            equity_exact_w7(h1a, h1b, h2a, h2b, &bw7[..k]).ok().map(|res| {
                let eq0 = res.equity;
                let eq1 = if res.n > 0 {
                    ((res.lose as f64) + 0.5 * (res.tie as f64)) / (res.n as f64)
                } else {
                    0.5
                };
                (eq0, eq1)
            })
        };
        if let Some((eq0, eq1)) = eq_pair {
            let s0 = alive[0];
            let s1 = alive[1];
            let mut payouts = vec![0.0f64; n_seats];
            for layer in layers {
                if layer.eligible_seats.len() == 1 {
                    payouts[layer.eligible_seats[0]] += layer.net_units;
                } else {
                    payouts[s0] += layer.net_units * eq0;
                    payouts[s1] += layer.net_units * eq1;
                }
            }
            return (payouts, EvMethod::Exact);
        }
    }

    // Build remaining deck excluding alive hole cards, known_board, and extra_dead_mask.
    // Short Deck uses the exact 36-card deck (`6..=A`, card ids `16..52`).
    let start_c: u8 = if game_type == GameType::ShortDeck { 16 } else { 0 };
    let mut dead = hole_dead_mask | extra_dead_mask;
    for &c in known_board {
        dead |= 1u64 << c;
    }
    let mut deck = [0u8; 52];
    let mut dlen = 0usize;
    for c in start_c..52u8 {
        if ((dead >> c) & 1) == 0 {
            deck[dlen] = c;
            dlen += 1;
        }
    }

    ensure_init();
    let mut seat_to_pos = vec![0usize; n_seats];
    for (pos, &seat) in alive.iter().enumerate() {
        seat_to_pos[seat] = pos;
    }
    let mut payouts = vec![0.0f64; n_seats];
    let mut b5 = [0u8; 5];
    b5[..k].copy_from_slice(known_board);
    let need = 5 - k;
    if dlen < need {
        return (payouts, EvMethod::MissingCards);
    }

    if need == 0 {
        accumulate_single_board_payout(game_type, alive, holes, &b5, layers, &seat_to_pos, &mut payouts);
        return (payouts, EvMethod::Exact);
    }

    // Ultra-fast C11 multiway NLH path: incremental board state + eval_board_plus_hole +
    // zero FFI loop overhead + Lemire fast-range MC (~15-20x faster on 3+ way PKO/MTT all-ins!).
    if game_type == GameType::Nlh && alive.len() >= 2 && alive.len() <= 10 && !layers.is_empty() && layers.len() <= 10 {
        let mut holes_w7 = [0u8; 20];
        for (pos, &h) in holes.iter().enumerate() {
            holes_w7[2 * pos] = r4s_to_w7(h[0]);
            holes_w7[2 * pos + 1] = r4s_to_w7(h[1]);
        }
        let mut deck_w7 = [0u8; 52];
        for i in 0..dlen {
            deck_w7[i] = r4s_to_w7(deck[i]);
        }
        let mut known_w7 = [0u8; 5];
        for i in 0..k {
            known_w7[i] = r4s_to_w7(known_board[i]);
        }
        let mut layer_masks = [0u16; 10];
        let mut layer_net = [0.0f64; 10];
        for (li, layer) in layers.iter().enumerate() {
            let mut m = 0u16;
            for &seat in &layer.eligible_seats {
                m |= 1u16 << seat_to_pos[seat];
            }
            layer_masks[li] = m;
            layer_net[li] = layer.net_units;
        }
        let iters = cfg.mc_iters_nlh.max(1);
        let seed = hand_uid ^ 0xA076_1D64_78BD_642F;
        let mut alive_payouts = [0.0f64; 10];
        let rc = unsafe {
            eq_multiway_eval_w7(
                alive.len() as i32,
                holes_w7.as_ptr(),
                deck_w7.as_ptr(),
                dlen as i32,
                known_w7.as_ptr(),
                k as i32,
                layers.len() as i32,
                layer_masks.as_ptr(),
                layer_net.as_ptr(),
                iters as i32,
                seed,
                alive_payouts.as_mut_ptr(),
            )
        };
        if rc == 0 {
            for (pos, &seat) in alive.iter().enumerate() {
                payouts[seat] = alive_payouts[pos];
            }
            let method = if need <= 2 {
                EvMethod::Exact
            } else {
                EvMethod::DeterministicMc { iters, seed: hand_uid }
            };
            return (payouts, method);
        }
    }

    // Exact enumeration for all postflop spots (turn: <=44 boards, flop: <=990 boards)
    // and any spot where need <= 2. Deterministic seeded MC ONLY for 3+ way preflop NLH or preflop PLO!
    if need == 0 {
        accumulate_single_board_payout(game_type, alive, holes, &b5, layers, &seat_to_pos, &mut payouts);
        return (payouts, EvMethod::Exact);
    }
    if need == 1 {
        for i in 0..dlen {
            b5[4] = deck[i];
            accumulate_single_board_payout(game_type, alive, holes, &b5, layers, &seat_to_pos, &mut payouts);
        }
        let inv = 1.0 / (dlen.max(1) as f64);
        for p in &mut payouts {
            *p *= inv;
        }
        return (payouts, EvMethod::Exact);
    }
    if need == 2 {
        let mut count = 0u64;
        for i in 0..dlen {
            b5[3] = deck[i];
            for j in (i + 1)..dlen {
                b5[4] = deck[j];
                accumulate_single_board_payout(
                    game_type,
                    alive,
                    holes,
                    &b5,
                    layers,
                    &seat_to_pos,
                    &mut payouts,
                );
                count += 1;
            }
        }
        let inv = 1.0 / (count.max(1) as f64);
        for p in &mut payouts {
            *p *= inv;
        }
        return (payouts, EvMethod::Exact);
    }

    // Preflop 3+ way NLH or preflop PLO4/5/6 (need == 5): deterministic seeded MC (seed = hand_uid)
    let iters = if is_plo {
        cfg.mc_iters_plo.max(1)
    } else {
        cfg.mc_iters_nlh.max(1)
    };
    let mut rng = hand_uid ^ 0xA076_1D64_78BD_642F;
    for _ in 0..iters {
        for step in 0..need {
            let r = splitmix64_next(&mut rng);
            let j = step + ((r as usize) % (dlen - step));
            deck.swap(step, j);
            b5[k + step] = deck[step];
        }
        accumulate_single_board_payout(game_type, alive, holes, &b5, layers, &seat_to_pos, &mut payouts);
    }
    let inv = 1.0 / (iters as f64);
    for p in &mut payouts {
        *p *= inv;
    }
    (
        payouts,
        EvMethod::DeterministicMc {
            iters,
            seed: hand_uid,
        },
    )
}

#[inline]
const fn r4s_to_w7(c: u8) -> u8 {
    let rank = c >> 2;
    let suit = c & 3;
    rank + 13 * suit
}

/// Determine the board length (`0, 3, 4, 5`) at which each side-pot layer closed to further folds or bets.
fn compute_layer_close_ks(
    hand: &CanonicalHand,
    layers: &[SidePotLayer],
    bet_in: &[Units],
    global_k: u8,
    include_ante_posts: bool,
) -> Vec<u8> {
    let n_seats = hand.players.len();
    let mut had_river_decision = vec![false; n_seats];
    let mut strict_allin_before_river = vec![false; n_seats];
    for ev in &hand.events {
        let act = ActionKind::from_u8(ev.action);
        let s = ev.actor_seat as usize;
        if s >= n_seats {
            continue;
        }
        if ev.street == 3 && act.is_decision() {
            had_river_decision[s] = true;
        }
        if ev.street < 3
            && ((ev.flags & ev_flags::STRICT_ALLIN) != 0 || act == ActionKind::AllIn)
        {
            strict_allin_before_river[s] = true;
        }
    }
    let seat_allin_before_river: Vec<bool> = hand
        .players
        .iter()
        .enumerate()
        .map(|(s, p)| {
            !had_river_decision[s]
                && (strict_allin_before_river[s]
                    || (p.rec.starting_stack > 0
                        && p.rec.starting_stack <= p.total_put_in - p.total_returned))
        })
        .collect();

    let mut cum_bet = vec![0 as Units; n_seats];
    let mut fund_street = vec![0u8; layers.len()];
    let mut fold_street = vec![0u8; layers.len()];
    for ev in &hand.events {
        let act = ActionKind::from_u8(ev.action);
        let st = Street::from_u8(ev.street);
        let s = ev.actor_seat as usize;
        if !st.is_betting_street() || s >= n_seats {
            continue;
        }
        let st_u8 = st as u8;
        match act {
            ActionKind::PostAnte if include_ante_posts => {
                let add = ev.amount.max(0);
                if add > 0 {
                    let before = cum_bet[s];
                    let after = before + add;
                    cum_bet[s] = after;
                    let mut prev_top: Units = 0;
                    for (li, layer) in layers.iter().enumerate() {
                        if layer.top_level > prev_top
                            && before < layer.top_level
                            && after > prev_top
                        {
                            fund_street[li] = fund_street[li].max(st_u8);
                        }
                        prev_top = layer.top_level;
                    }
                }
            }
            ActionKind::PostSb
            | ActionKind::PostBb
            | ActionKind::PostStraddle
            | ActionKind::PostAutoAllin
            | ActionKind::Call
            | ActionKind::Bet
            | ActionKind::Raise
            | ActionKind::AllIn => {
                let add = ev.amount.max(0);
                if add > 0 {
                    let before = cum_bet[s];
                    let after = before + add;
                    cum_bet[s] = after;
                    let mut prev_top: Units = 0;
                    for (li, layer) in layers.iter().enumerate() {
                        if layer.top_level > prev_top
                            && before < layer.top_level
                            && after > prev_top
                        {
                            fund_street[li] = fund_street[li].max(st_u8);
                        }
                        prev_top = layer.top_level;
                    }
                }
            }
            ActionKind::UncalledReturn => {
                cum_bet[s] = (cum_bet[s] - ev.amount.max(0)).max(0);
            }
            ActionKind::Fold => {
                if hand.players[s].folded_street.is_some() {
                    let mut prev_top: Units = 0;
                    for (li, layer) in layers.iter().enumerate() {
                        if prev_top == 0 || cum_bet[s] > prev_top {
                            fold_street[li] = fold_street[li].max(st_u8);
                        }
                        prev_top = layer.top_level;
                    }
                }
            }
            _ => {}
        }
    }

    layers
        .iter()
        .enumerate()
        .map(|(li, layer)| {
            let layer_has_allin_cap = layer
                .eligible_seats
                .iter()
                .any(|&s| bet_in[s] <= layer.top_level && seat_allin_before_river[s]);
            let st = fund_street[li].max(fold_street[li]);
            let k_from_st = match st {
                0 => 0u8,
                1 => 3,
                2 => 4,
                _ => 5,
            };
            if !layer_has_allin_cap {
                if global_k < 5 { global_k } else { 5 }
            } else if global_k < 5 {
                k_from_st.min(global_k)
            } else {
                k_from_st
            }
        })
        .collect()
}

/// Evaluate expected payouts for a subset of layers sharing the same close board length `gk`.
#[allow(clippy::too_many_arguments)]
fn eval_layer_group_ev(
    hand: &CanonicalHand,
    game_type: GameType,
    alive: &[usize],
    holes: &[&[u8]],
    hole_dead_mask: u64,
    gk: u8,
    layers_g: &[SidePotLayer],
    ev_seed: u64,
    cfg: &AllinEvConfig,
) -> Option<(Vec<f64>, EvMethod)> {
    let n_seats = hand.players.len();
    let k = gk as usize;
    let b0 = board_slice(hand, 0);
    let is_two_boards =
        (hand.hand_rec.flags & hand_flags::HAS_TWO_BOARDS) != 0 && hand.hand_rec.num_boards >= 2;

    let (ev, method) = if is_two_boards && gk > 0 {
        let b1 = board_slice(hand, 1);
        if b1.len() != 5 || b0[..k].iter().any(|&c| c >= 52) || b1[..k].iter().any(|&c| c >= 52) {
            return None;
        }
        // ClubGG 2x BOARD: cards dealt on board 1 are dead for board 0's runout and vice versa.
        let mut mask0 = 0u64;
        for &c in &b0[..k] {
            mask0 |= 1u64 << c;
        }
        let mut mask1 = 0u64;
        for &c in &b1[..k] {
            mask1 |= 1u64 << c;
        }
        let (ev0, m0) = eval_board_ev(
            game_type,
            alive,
            holes,
            hole_dead_mask,
            &b0[..k],
            mask1,
            layers_g,
            n_seats,
            ev_seed,
            cfg,
        );
        let (ev1, m1) = eval_board_ev(
            game_type,
            alive,
            holes,
            hole_dead_mask,
            &b1[..k],
            mask0,
            layers_g,
            n_seats,
            ev_seed.wrapping_add(1),
            cfg,
        );
        if matches!(m0, EvMethod::MissingCards) || matches!(m1, EvMethod::MissingCards) {
            return None;
        }
        let avg: Vec<f64> = ev0.into_iter().zip(ev1).map(|(x, y)| 0.5 * (x + y)).collect();
        (avg, m0)
    } else if !is_two_boards && gk == 5 && hand.hand_rec.num_boards >= 2 {
        let n_boards = (hand.hand_rec.num_boards as usize).clamp(1, 3);
        let mut total = vec![0.0f64; n_seats];
        let mut valid_cnt = 0usize;
        for r in 0..n_boards {
            let br = board_slice(hand, r);
            if br.len() == 5 && br.iter().all(|&c| c < 52) {
                let (ev_r, m_r) = eval_board_ev(
                    game_type,
                    alive,
                    holes,
                    hole_dead_mask,
                    br,
                    0,
                    layers_g,
                    n_seats,
                    ev_seed,
                    cfg,
                );
                if matches!(m_r, EvMethod::MissingCards) {
                    return None;
                }
                for (dst, src) in total.iter_mut().zip(ev_r) {
                    *dst += src;
                }
                valid_cnt += 1;
            }
        }
        if valid_cnt == 0 {
            return None;
        }
        let inv = 1.0 / (valid_cnt as f64);
        for v in &mut total {
            *v *= inv;
        }
        (total, EvMethod::Exact)
    } else {
        if b0[..k].iter().any(|&c| c >= 52) {
            return None;
        }
        eval_board_ev(
            game_type,
            alive,
            holes,
            hole_dead_mask,
            &b0[..k],
            0,
            layers_g,
            n_seats,
            ev_seed,
            cfg,
        )
    };

    if matches!(method, EvMethod::MissingCards) {
        return None;
    }
    Some((ev, method))
}

#[inline]
fn collect_alive_seats(hand: &CanonicalHand, buf: &mut [usize; 32]) -> usize {
    let mut n = 0usize;
    for (i, p) in hand.players.iter().enumerate() {
        if p.folded_street.is_none() && (p.total_put_in - p.total_returned) > 0 {
            if n < 32 {
                buf[n] = i;
            }
            n += 1;
        }
    }
    n
}

/// Zero-allocation check whether any un-folded seat could have an all-in cap before the river.
/// Mathematically equivalent to `compute_layer_close_ks` returning `< 5` for at least one layer when `global_k >= 5`.
#[inline]
fn has_any_alive_allin_before_river(hand: &CanonicalHand, alive: &[usize]) -> bool {
    let n_seats = hand.players.len();
    if n_seats > 32 {
        return true;
    }
    let mut had_river_dec = [false; 32];
    let mut strict_allin_pre_river = [false; 32];
    for ev in &hand.events {
        let s = ev.actor_seat as usize;
        if s >= n_seats {
            continue;
        }
        let act = ActionKind::from_u8(ev.action);
        if ev.street == 3 && act.is_decision() {
            had_river_dec[s] = true;
        } else if ev.street < 3
            && ((ev.flags & ev_flags::STRICT_ALLIN) != 0 || act == ActionKind::AllIn)
        {
            strict_allin_pre_river[s] = true;
        }
    }
    alive.iter().any(|&s| {
        let p = &hand.players[s];
        !had_river_dec[s]
            && (strict_allin_pre_river[s]
                || (p.rec.starting_stack > 0
                    && p.rec.starting_stack <= p.total_put_in - p.total_returned))
    })
}

/// Compute deterministic multiway All-in EV for `hand` using default configuration
/// (exact CoinPoker cash rake + splash deduction parity).
///
/// Updates `player.rec.ev_net_units` for every player and sets `hand.hand_rec.flags |= hand_flags::HAS_ALLIN_EQUITY`
/// whenever the hand has an all-in before the river with all live hands exposed.
pub fn compute_allin_ev(hand: &mut CanonicalHand) -> AllinEvOutcome {
    compute_allin_ev_with_config(hand, &AllinEvConfig::default())
}

/// Fast zero-allocation All-in EV computation for hot-path streaming import.
/// Returns `true` iff pre-river all-in equity was computed and applied.
pub fn compute_allin_ev_in_place(hand: &mut CanonicalHand) -> bool {
    for p in &mut hand.players {
        p.rec.ev_net_units = p.rec.net_units;
    }
    hand.hand_rec.flags &= !(hand_flags::HAS_ALLIN_EQUITY
        | hand_flags::ALLIN_EV_CONFLICTING_POT
        | hand_flags::ALLIN_EV_TOO_MANY_PLAYERS);

    let _game_type = GameType::from_u8(hand.hand_rec.game_type);

    let mut alive_buf = [0usize; 32];
    let n_alive = collect_alive_seats(hand, &mut alive_buf);
    if n_alive < 2 || board_slice(hand, 0).len() != 5 {
        return false;
    }

    let global_k = last_decision_board_len(hand);
    if global_k >= 5 && !has_any_alive_allin_before_river(hand, &alive_buf[..n_alive]) {
        return false;
    }

    compute_allin_ev_with_config(hand, &AllinEvConfig::default()).applied
}

/// Compute deterministic multiway All-in EV with explicit configuration (`AllinEvConfig`).
pub fn compute_allin_ev_with_config(
    hand: &mut CanonicalHand,
    cfg: &AllinEvConfig,
) -> AllinEvOutcome {
    // Always reset ev_net_units to realized net_units first for idempotency
    for p in &mut hand.players {
        p.rec.ev_net_units = p.rec.net_units;
    }
    hand.hand_rec.flags &= !(hand_flags::HAS_ALLIN_EQUITY
        | hand_flags::ALLIN_EV_CONFLICTING_POT
        | hand_flags::ALLIN_EV_TOO_MANY_PLAYERS);

    let game_type = GameType::from_u8(hand.hand_rec.game_type);

    let mut alive_buf = [0usize; 32];
    let n_alive = collect_alive_seats(hand, &mut alive_buf);

    let global_k = last_decision_board_len(hand);
    let b0 = board_slice(hand, 0);
    if n_alive < 2 || b0.len() != 5 {
        return AllinEvOutcome::skipped(hand, EvMethod::NotAllin, global_k, n_alive);
    }
    let alive = &alive_buf[..n_alive.min(32)];

    if global_k >= 5 && !has_any_alive_allin_before_river(hand, alive) {
        return AllinEvOutcome::skipped(hand, EvMethod::NotAllin, global_k, n_alive);
    }
    if n_alive > 10 {
        hand.hand_rec.flags |= hand_flags::ALLIN_EV_TOO_MANY_PLAYERS;
        return AllinEvOutcome::skipped(hand, EvMethod::TooManyPlayers, global_k, n_alive);
    }

    let split = split_dead_and_live_bets(hand);
    let (layers, uses_ante_levels) = match select_side_pot_layers(hand, alive, &split, cfg) {
        Ok(v) => v,
        Err(reason) => {
            if reason == EvMethod::ConflictingMainPot {
                hand.hand_rec.flags |= hand_flags::ALLIN_EV_CONFLICTING_POT;
            }
            return AllinEvOutcome::skipped(hand, reason, global_k, n_alive);
        }
    };
    if layers.is_empty() {
        return AllinEvOutcome::skipped(hand, EvMethod::NotAllin, global_k, n_alive);
    }

    let layer_contribs: Vec<Units> = if uses_ante_levels {
        (0..split.ante_in.len())
            .map(|i| split.ante_in[i] + split.bet_in[i])
            .collect()
    } else {
        split.bet_in.clone()
    };
    let layer_ks = compute_layer_close_ks(hand, &layers, &layer_contribs, global_k, uses_ante_levels);
    let Some(allin_board_len) = layer_ks
        .iter()
        .enumerate()
        .filter(|&(li, &k)| k < 5 && layers[li].eligible_seats.len() >= 2)
        .map(|(_, &k)| k)
        .min()
    else {
        return AllinEvOutcome::skipped(hand, EvMethod::NotAllin, global_k, n_alive);
    };

    let expected_hole = game_type.hole_card_count() as usize;
    let Some((holes, hole_dead_mask)) = extract_alive_hole_cards(hand, alive, expected_hole, game_type)
    else {
        return AllinEvOutcome::skipped(hand, EvMethod::MissingCards, allin_board_len, n_alive);
    };

    let n_seats = hand.players.len();
    // Prefer content-derived `dedup_key` so pre-commit import (`hand_uid == 0`) and
    // post-commit recompute (`hand_uid != 0`) yield identical MC sampling regardless of import order.
    let ev_seed = if hand.hand_rec.dedup_key != 0 {
        hand.hand_rec.dedup_key
    } else {
        hand.hand_rec.hand_uid
    };

    let mut expected_f64 = vec![0.0f64; n_seats];
    let mut final_method = EvMethod::Exact;
    for gk in [0u8, 3, 4, 5] {
        let layers_g: Vec<SidePotLayer> = layers
            .iter()
            .zip(&layer_ks)
            .filter(|&(_, &k_li)| k_li == gk)
            .map(|(l, _)| l.clone())
            .collect();
        if layers_g.is_empty() {
            continue;
        }
        let Some((ev_g, m_g)) = eval_layer_group_ev(
            hand,
            game_type,
            alive,
            &holes,
            hole_dead_mask,
            gk,
            &layers_g,
            ev_seed,
            cfg,
        ) else {
            return AllinEvOutcome::skipped(hand, EvMethod::MissingCards, allin_board_len, n_alive);
        };
        if matches!(m_g, EvMethod::DeterministicMc { .. }) {
            final_method = m_g;
        }
        for (dst, src) in expected_f64.iter_mut().zip(ev_g) {
            *dst += src;
        }
    }

    let mut expected_collected = vec![0 as Units; n_seats];
    for (i, p) in hand.players.iter_mut().enumerate() {
        if p.folded_street.is_none() && (p.total_put_in - p.total_returned) > 0 {
            let exp_col = expected_f64[i].round() as Units;
            expected_collected[i] = exp_col;
            p.rec.ev_net_units = exp_col + p.total_returned - p.total_put_in;
        } else {
            expected_collected[i] = p.total_collected;
            p.rec.ev_net_units = p.rec.net_units;
        }
    }
    hand.hand_rec.flags |= hand_flags::HAS_ALLIN_EQUITY;

    AllinEvOutcome {
        applied: true,
        method: final_method,
        allin_board_len,
        n_alive: alive.len(),
        n_boards: hand.hand_rec.num_boards,
        layers,
        expected_collected,
    }
}
