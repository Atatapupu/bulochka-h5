//! Shared streaming import pipeline for `pd-ffi`:
//! file / folder / `.gz` / `.zip` -> parallel room parsers -> `canonicalize_and_verify`
//! -> `pd_equity::enrich_hand` -> optional `pd_equity::compute_allin_ev` -> `Database::ingest_hands`.

use pd_equity::{compute_allin_ev, enrich_hand};
use pd_model::{canonicalize_and_verify, CanonicalHand, QuarantineReason};
use pd_parsers::archive::{parse_hands_parallel, stream_hands_from_path};
use pd_storage::Database;
use std::path::Path;
use std::time::Instant;

/// Import a single file, archive (`.zip`/`.gz`), or recursive directory into `db`.
pub fn import_path_into_db(
    db: &mut Database,
    path: &Path,
    run_allin_ev: bool,
    threads: usize,
) -> Result<serde_json::Value, String> {
    if !path.exists() {
        return Err(format!("import path does not exist: {}", path.display()));
    }
    let t0 = Instant::now();
    let mut raw_blocks: Vec<String> = Vec::new();
    stream_hands_from_path(path, |_src, raw| {
        raw_blocks.push(raw);
    })
    .map_err(|e| format!("failed reading {}: {e}", path.display()))?;

    let raw_blocks_seen = raw_blocks.len() as u64;
    let parsed = parse_hands_parallel(&raw_blocks, threads.clamp(1, 8));

    let mut canonical: Vec<CanonicalHand> = Vec::with_capacity(parsed.len());
    let mut quarantined: Vec<(String, String, QuarantineReason)> = Vec::new();

    for (raw_text, res) in raw_blocks.into_iter().zip(parsed.into_iter()) {
        match res {
            Ok(raw_hand) => {
                let room_str = raw_hand.room.as_str().to_string();
                match canonicalize_and_verify(raw_hand, 0, 0) {
                    Ok(mut ch) => {
                        enrich_hand(&mut ch);
                        if run_allin_ev {
                            let _ = compute_allin_ev(&mut ch);
                        }
                        canonical.push(ch);
                    }
                    Err(reason) => {
                        let snippet: String = raw_text.chars().take(512).collect();
                        quarantined.push((room_str, snippet, reason));
                    }
                }
            }
            Err(reason) => {
                let snippet: String = raw_text.chars().take(512).collect();
                quarantined.push(("unknown".to_string(), snippet, reason));
            }
        }
    }

    let source_str = path.display().to_string();
    let receipt = db
        .ingest_hands(&source_str, canonical, quarantined)
        .map_err(|e| format!("ingest failed: {e}"))?;

    let elapsed = t0.elapsed().as_secs_f64();
    let duration_ms = elapsed * 1000.0;
    let hands_per_sec = if elapsed > 0.0 {
        (raw_blocks_seen as f64) / elapsed
    } else {
        0.0
    };

    Ok(serde_json::json!({
        "source_path": source_str,
        "receipt": receipt,
        "raw_blocks_seen": raw_blocks_seen,
        "duration_ms": duration_ms,
        "hands_per_sec": hands_per_sec,
    }))
}
