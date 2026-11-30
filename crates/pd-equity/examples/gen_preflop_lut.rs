//! One-time generator for the bit-exact static 2-way preflop NLH equity lookup table
//! (`crates/pd-equity/src/preflop_hu_lut.bin`).
//!
//! Enumerates every canonical suit-isomorphic orbit of `(h1a, h1b) vs (h2a, h2b)` (using the exact
//! same `canonical_preflop_hu_key` function as `allin_ev.rs`), evaluates exact `C(48, 5) = 1,712,304`
//! boards via C11 `equity_exact_w7`, and writes sorted packed `(key: u32, win2_plus_tie: u32)`
//! entries (8 bytes/entry, ~131 KB total) so runtime preflop HU All-in EV is O(1) (~15 ns) with
//! zero warmup and 0.000000% loss of exactness.

use pd_equity::{canonical_preflop_hu_key, equity_exact_w7};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

#[inline]
const fn r4s_to_w7(c: u8) -> u8 {
    let rank = c >> 2;
    let suit = c & 3;
    rank + 13 * suit
}

fn main() {
    let t0 = Instant::now();
    let out_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("crates/pd-equity/src/preflop_hu_lut.bin"));
    let threads: usize = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(8)
        .clamp(1, 16);

    // 1. Discover every distinct canonical orbit across all 812,175 unordered 2-hand NLH pairs.
    let mut orbits: BTreeMap<u32, (u8, u8, u8, u8)> = BTreeMap::new();
    for h1a in 0u8..52 {
        for h1b in (h1a + 1)..52 {
            for h2a in (h1a + 1)..52 {
                if h2a == h1b {
                    continue;
                }
                for h2b in (h2a + 1)..52 {
                    if h2b == h1b {
                        continue;
                    }
                    let (key, swapped) = canonical_preflop_hu_key(h1a, h1b, h2a, h2b);
                    orbits.entry(key).or_insert_with(|| {
                        if swapped {
                            (h2a, h2b, h1a, h1b)
                        } else {
                            (h1a, h1b, h2a, h2b)
                        }
                    });
                }
            }
        }
    }

    let items: Vec<(u32, (u8, u8, u8, u8))> = orbits.into_iter().collect();
    let total = items.len();
    println!(
        "Discovered {total} canonical HU preflop orbits in {:.2}s; evaluating on {threads} threads...",
        t0.elapsed().as_secs_f64()
    );

    // 2. Evaluate all orbits in parallel using C11 `equity_exact_w7` (exact C(48,5) = 1,712,304 boards).
    let done = AtomicUsize::new(0);
    let t_eval = Instant::now();
    let chunk_size = total.div_ceil(threads);
    let results: Vec<Vec<(u32, u32)>> = std::thread::scope(|s| {
        let handles: Vec<_> = items
            .chunks(chunk_size)
            .map(|slice| {
                let done_ref = &done;
                s.spawn(move || {
                    let mut out = Vec::with_capacity(slice.len());
                    for &(key, (h1a, h1b, h2a, h2b)) in slice {
                        let res = equity_exact_w7(
                            r4s_to_w7(h1a),
                            r4s_to_w7(h1b),
                            r4s_to_w7(h2a),
                            r4s_to_w7(h2b),
                            &[],
                        )
                        .expect("equity_exact_w7 failed");
                        assert_eq!(res.n, 1_712_304, "expected exact C(48,5) = 1,712,304 boards");
                        let win2_plus_tie = (res.win as u32) * 2 + (res.tie as u32);
                        out.push((key, win2_plus_tie));
                        let cur = done_ref.fetch_add(1, Ordering::Relaxed) + 1;
                        if cur % 2000 == 0 || cur == total {
                            eprintln!(
                                "  progress: {cur}/{total} ({:.1}%) in {:.1}s",
                                (cur as f64 / total as f64) * 100.0,
                                t_eval.elapsed().as_secs_f64()
                            );
                        }
                    }
                    out
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    // 3. Flatten (already sorted by key since BTreeMap was sorted and chunks preserve order) & verify
    let mut flat: Vec<(u32, u32)> = Vec::with_capacity(total);
    for mut part in results {
        flat.append(&mut part);
    }
    for w in flat.windows(2) {
        assert!(w[0].0 < w[1].0, "keys must be strictly ascending");
    }

    // 4. Write packed little-endian `(key: u32, win2_plus_tie: u32)` binary table
    let mut writer = BufWriter::new(File::create(&out_path).expect("create lut file"));
    for &(key, w2t) in &flat {
        writer.write_all(&key.to_le_bytes()).unwrap();
        writer.write_all(&w2t.to_le_bytes()).unwrap();
    }
    writer.flush().unwrap();

    println!(
        "LUT_GEN_OK orbits={} bytes={} path={} elapsed={:.2}s",
        flat.len(),
        flat.len() * 8,
        out_path.display(),
        t0.elapsed().as_secs_f64()
    );
}
