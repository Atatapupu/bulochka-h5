//! Honest numerical statistics and exact distribution helpers for AntiFraud & Research.
//!
//! Strictly follows the PokerDesk honesty canon:
//! - ZERO medians anywhere: only count `n`, `sum`, arithmetic `mean`, `min..max`, and standard deviation `std_dev` (sigma).
//! - Missing / empty sample -> `None` (rendered as `"--"` / `NO_DATA`), never `0`.
//! - Exact deterministic RNG (`SplitMix64`) and exact multivariate hypergeometric sampling for `thinning_null`.

use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// Bounded Rayon pool for AntiFraud parallel segment/player evaluations (scales cleanly up to 12 threads).
pub(crate) fn antifraud_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map(|n| ((n.get() * 2) / 3).clamp(4, 12))
            .unwrap_or(4);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .stack_size(8 * 1024 * 1024)
            .thread_name(|i| format!("pd-antifraud-{i}"))
            .build()
            .expect("failed to build pd-antifraud thread pool")
    })
}

/// Honest summary statistics over a numeric sample (strictly NO medians!).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HonestSummary {
    pub n: u64,
    pub sum: f64,
    /// Arithmetic mean (`None` when `n == 0`).
    pub mean: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// Population standard deviation sigma (`None` when `n == 0`, `Some(0.0)` when `n == 1`).
    pub std_dev: Option<f64>,
}

impl HonestSummary {
    pub fn from_iter<I>(iter: I) -> Self
    where
        I: IntoIterator<Item = f64>,
    {
        let mut n = 0u64;
        let mut sum = 0.0f64;
        let mut mean = 0.0f64;
        let mut m2 = 0.0f64;
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;

        // Welford single-pass numerically stable mean & variance
        for x in iter {
            if !x.is_finite() {
                continue;
            }
            n += 1;
            sum += x;
            let delta = x - mean;
            mean += delta / (n as f64);
            let delta2 = x - mean;
            m2 += delta * delta2;
            if x < min_v {
                min_v = x;
            }
            if x > max_v {
                max_v = x;
            }
        }

        if n == 0 {
            return Self::default();
        }
        let variance = (m2 / (n as f64)).max(0.0);
        Self {
            n,
            sum,
            mean: Some(mean),
            min: Some(min_v),
            max: Some(max_v),
            std_dev: Some(variance.sqrt()),
        }
    }

    pub fn from_slice(values: &[f64]) -> Self {
        Self::from_iter(values.iter().copied())
    }

    pub fn display_mean(&self, decimals: usize) -> String {
        match self.mean {
            Some(v) => format!("{v:.decimals$}"),
            None => "--".to_string(),
        }
    }
}

/// Round to fixed decimals only for display/export; internal math stays unrounded f64.
#[inline]
pub fn round_opt(v: Option<f64>, decimals: i32) -> Option<f64> {
    let x = v?;
    if !x.is_finite() {
        return None;
    }
    let f = 10f64.powi(decimals);
    Some((x * f).round() / f)
}

/// Lanczos approximation for `ln(Gamma(z))` (accurate to ~1e-15 for `z > 0`).
pub fn ln_gamma(z: f64) -> f64 {
    const COEFFS: [f64; 9] = [
        0.999_999_999_999_809_93,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if z < 0.5 {
        return std::f64::consts::PI.ln()
            - (std::f64::consts::PI * z).sin().ln()
            - ln_gamma(1.0 - z);
    }
    let z = z - 1.0;
    let mut x = COEFFS[0];
    for (i, &c) in COEFFS.iter().enumerate().skip(1) {
        x += c / (z + i as f64);
    }
    let t = z + 7.5;
    0.5 * (2.0 * std::f64::consts::PI).ln() + (z + 0.5) * t.ln() - t + x.ln()
}

/// Regularized lower incomplete gamma `P(a, x)` via series expansion (best for `x < a + 1`).
fn gamma_p_series(a: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    let gln = ln_gamma(a);
    let mut ap = a;
    let mut sum = 1.0 / a;
    let mut del = sum;
    for _ in 0..500 {
        ap += 1.0;
        del *= x / ap;
        sum += del;
        if del.abs() < sum.abs() * 1e-14 {
            break;
        }
    }
    (sum * (-x + a * x.ln() - gln).exp()).clamp(0.0, 1.0)
}

/// Regularized upper incomplete gamma `Q(a, x)` via modified Lentz continued fraction (best for `x >= a + 1`).
fn gamma_q_cf(a: f64, x: f64) -> f64 {
    let gln = ln_gamma(a);
    const FPMIN: f64 = 1e-300;
    let mut b = x + 1.0 - a;
    let mut c = 1.0 / FPMIN;
    let mut d = 1.0 / b;
    let mut h = d;
    for i in 1..=500 {
        let an = -(i as f64) * ((i as f64) - a);
        b += 2.0;
        d = an * d + b;
        if d.abs() < FPMIN {
            d = FPMIN;
        }
        c = b + an / c;
        if c.abs() < FPMIN {
            c = FPMIN;
        }
        d = 1.0 / d;
        let del = d * c;
        h *= del;
        if (del - 1.0).abs() < 1e-14 {
            break;
        }
    }
    ((-x + a * x.ln() - gln).exp() * h).clamp(0.0, 1.0)
}

/// Upper-tail survival function `P(Chi2_df >= x2)` (`chi2_sf`), accurate across all `df >= 1`.
pub fn chi2_sf(x2: f64, df: usize) -> f64 {
    if df == 0 || !x2.is_finite() {
        return f64::NAN;
    }
    if x2 <= 0.0 {
        return 1.0;
    }
    let a = 0.5 * (df as f64);
    let x = 0.5 * x2;
    if x < a + 1.0 {
        (1.0 - gamma_p_series(a, x)).clamp(0.0, 1.0)
    } else {
        gamma_q_cf(a, x)
    }
}

/// Two-sided normal p-value `P(|Z| >= |z|)` via exact regularized gamma `Q(0.5, z^2 / 2)`.
pub fn normal_p_two_sided(z: f64) -> f64 {
    if !z.is_finite() {
        return f64::NAN;
    }
    chi2_sf(z * z, 1)
}

/// Deterministic fast 64-bit PRNG (`SplitMix64`) for zero-drift `thinning_null` resampling.
#[derive(Clone, Debug)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform float in `[0, 1)`.
    #[inline]
    pub fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    /// Uniform integer in `0..bound`.
    #[inline]
    pub fn gen_range_u64(&mut self, bound: u64) -> u64 {
        if bound <= 1 {
            return 0;
        }
        let zone = u64::MAX - (u64::MAX % bound);
        loop {
            let r = self.next_u64();
            if r < zone {
                return r % bound;
            }
        }
    }
}

/// Log-binomial coefficient `ln(C(n, k))`.
#[inline]
fn ln_choose(n: u64, k: u64) -> f64 {
    if k > n {
        return f64::NEG_INFINITY;
    }
    ln_gamma((n + 1) as f64) - ln_gamma((k + 1) as f64) - ln_gamma((n - k + 1) as f64)
}

/// Exact univariate hypergeometric draw: drawing `draws` items without replacement from a population
/// of `good + bad` items (`good` successes, `bad` failures).
pub fn sample_hypergeometric(rng: &mut SplitMix64, good: u64, bad: u64, draws: u64) -> u64 {
    let total = good + bad;
    if draws == 0 || good == 0 {
        return 0;
    }
    if draws >= total {
        return good;
    }
    if bad == 0 {
        return draws.min(good);
    }

    // For small draws, direct sequential urn simulation is exact and O(draws).
    if draws <= 64 {
        let mut g = good;
        let mut rem = total;
        let mut hits = 0u64;
        for _ in 0..draws {
            if g == 0 {
                break;
            }
            if rng.gen_range_u64(rem) < g {
                hits += 1;
                g -= 1;
            }
            rem -= 1;
        }
        return hits;
    }

    // For larger draws, exact mode-anchored inverse-CDF sampling over support `[lo, hi]`.
    let lo = draws.saturating_sub(bad);
    let hi = good.min(draws);
    if lo == hi {
        return lo;
    }
    let mode = (((good + 1) as u128 * (draws + 1) as u128) / ((total + 2) as u128)) as u64;
    let mode = mode.clamp(lo, hi);

    let log_denom = ln_choose(total, draws);
    let log_pmf = |k: u64| -> f64 { ln_choose(good, k) + ln_choose(bad, draws - k) - log_denom };

    let p_mode = log_pmf(mode).exp();
    let mut u = rng.next_f64();
    if u < p_mode {
        return mode;
    }
    u -= p_mode;

    let mut k_down = mode;
    let mut p_down = p_mode;
    let mut k_up = mode;
    let mut p_up = p_mode;

    loop {
        let can_down = k_down > lo;
        let can_up = k_up < hi;
        if !can_down && !can_up {
            return mode;
        }
        if can_down {
            // Ratio P(k-1) / P(k) = k * (bad - draws + k) / ((good - k + 1) * (draws - k + 1))
            let num = (k_down as f64) * ((bad - draws + k_down) as f64);
            let den = ((good - k_down + 1) as f64) * ((draws - k_down + 1) as f64);
            p_down *= num / den;
            k_down -= 1;
            if u < p_down {
                return k_down;
            }
            u -= p_down;
        }
        if can_up {
            // Ratio P(k+1) / P(k) = (good - k) * (draws - k) / ((k + 1) * (bad - draws + k + 1))
            let num = ((good - k_up) as f64) * ((draws - k_up) as f64);
            let den = ((k_up + 1) as f64) * ((bad - draws + k_up + 1) as f64);
            p_up *= num / den;
            k_up += 1;
            if u < p_up {
                return k_up;
            }
            u -= p_up;
        }
        if p_down < 1e-18 && p_up < 1e-18 {
            return mode;
        }
    }
}

/// Exact multivariate hypergeometric sample: draw `draw_n` items without replacement from category `counts`.
pub fn sample_multivariate_hypergeometric(
    rng: &mut SplitMix64,
    counts: &[u64],
    draw_n: u64,
) -> Vec<u64> {
    let total: u64 = counts.iter().sum();
    if draw_n >= total {
        return counts.to_vec();
    }
    let mut out = vec![0u64; counts.len()];
    let mut rem_draws = draw_n;
    let mut rem_total = total;
    for (i, &c) in counts.iter().enumerate() {
        if rem_draws == 0 {
            break;
        }
        if i + 1 == counts.len() {
            out[i] = rem_draws.min(c);
            break;
        }
        let bad = rem_total.saturating_sub(c);
        let picked = sample_hypergeometric(rng, c, bad, rem_draws);
        out[i] = picked;
        rem_draws = rem_draws.saturating_sub(picked);
        rem_total = bad;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn honest_summary_no_medians_and_exact_moments() {
        let empty = HonestSummary::from_slice(&[]);
        assert_eq!(empty.n, 0);
        assert_eq!(empty.mean, None);
        assert_eq!(empty.display_mean(2), "--");

        let s = HonestSummary::from_slice(&[2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0]);
        assert_eq!(s.n, 8);
        assert!((s.sum - 40.0).abs() < 1e-12);
        assert!((s.mean.unwrap() - 5.0).abs() < 1e-12);
        assert_eq!(s.min, Some(2.0));
        assert_eq!(s.max, Some(9.0));
        assert!((s.std_dev.unwrap() - 2.0).abs() < 1e-12);
    }

    #[test]
    fn chi2_sf_known_critical_values() {
        // df=1: x2=3.8414588 -> p ≈ 0.05
        assert!((chi2_sf(3.8414588, 1) - 0.05).abs() < 1e-4);
        // df=2: exact exp(-x/2)
        assert!((chi2_sf(5.9914645, 2) - 0.05).abs() < 1e-4);
        // df=10: x2=18.307038 -> p ≈ 0.05; x2=23.20925 -> p ≈ 0.01
        assert!((chi2_sf(18.307038, 10) - 0.05).abs() < 1e-4);
        assert!((chi2_sf(23.20925, 10) - 0.01).abs() < 1e-4);
        // df=50: x2=67.5048 -> p ≈ 0.05
        assert!((chi2_sf(67.5048, 50) - 0.05).abs() < 1e-3);
        // normal p-value: z=1.95996 -> p ≈ 0.05
        assert!((normal_p_two_sided(1.959964) - 0.05).abs() < 1e-4);
    }

    #[test]
    fn multivariate_hypergeometric_preserves_totals_and_bounds() {
        let mut rng = SplitMix64::new(42);
        let pop = [120u64, 80, 200];
        let mut sum0 = 0u64;
        let trials = 2_000u64;
        for _ in 0..trials {
            let draw = sample_multivariate_hypergeometric(&mut rng, &pop, 100);
            assert_eq!(draw.iter().sum::<u64>(), 100);
            for (d, p) in draw.iter().zip(pop.iter()) {
                assert!(d <= p);
            }
            sum0 += draw[0];
        }
        // Expected mean of draw[0] = 100 * 120 / 400 = 30.0
        let mean0 = (sum0 as f64) / (trials as f64);
        assert!((mean0 - 30.0).abs() < 0.6, "mean0={mean0}");
    }
}
