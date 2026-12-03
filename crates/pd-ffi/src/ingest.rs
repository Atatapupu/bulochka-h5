//! Shared streaming import pipeline for `pd-ffi`:
//! file / folder / `.gz` / `.zip` -> parallel room parsers -> `canonicalize_and_verify`
//! -> `pd_equity::enrich_hand` -> optional `pd_equity::compute_allin_ev` -> `Database::append_upload_chunk`.

use pd_equity::{compute_allin_ev, enrich_hand};
use pd_model::{canonicalize_and_verify, CanonicalHand, QuarantineReason};
use pd_parsers::archive::{parse_hands_parallel, stream_hands_from_path_with_cancel};
use pd_storage::{Database, IngestOptions};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

const FFI_IMPORT_BATCH_HANDS: usize = 32_768;

/// Streaming, cancellable batched import into `db` (bounds peak RAM to `FFI_IMPORT_BATCH_HANDS`).
pub fn import_path_into_db_with_cancel(
    db: &mut Database,
    path: &Path,
    run_allin_ev: bool,
    threads: usize,
    cancel: Option<&AtomicBool>,
) -> Result<serde_json::Value, String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("import cancelled".to_string());
    }
    if !path.exists() {
        return Err(format!("import path does not exist: {}", path.display()));
    }
    let t0 = Instant::now();
    let source_str = path.display().to_string();
    let n_threads = threads.clamp(1, 8);
    let upload_id = db
        .begin_streaming_upload(&source_str, IngestOptions::default())
        .map_err(|e| format!("begin_streaming_upload failed: {e}"))?;

    let mut raw_blocks: Vec<String> = Vec::with_capacity(4096);
    let mut blast_hints: Vec<bool> = Vec::with_capacity(4096);
    let mut raw_blocks_seen = 0u64;
    let mut flush_err: Option<String> = None;

    let flush_batch = |db: &mut Database,
                       raw_blocks: &mut Vec<String>,
                       blast_hints: &mut Vec<bool>,
                       raw_blocks_seen: &mut u64|
     -> Result<(), String> {
        if raw_blocks.is_empty() {
            return Ok(());
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("import cancelled".to_string());
        }
        let batch = std::mem::take(raw_blocks);
        let hints = std::mem::take(blast_hints);
        *raw_blocks_seen += batch.len() as u64;
        let parsed = parse_hands_parallel(&batch, n_threads);

        let mut canonical: Vec<CanonicalHand> = Vec::with_capacity(parsed.len());
        let mut quarantined: Vec<(String, String, QuarantineReason)> = Vec::new();
        for ((raw_text, res), is_blast_src) in batch
            .into_iter()
            .zip(parsed.into_iter())
            .zip(hints.into_iter().chain(std::iter::repeat(false)))
        {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err("import cancelled".to_string());
            }
            match res {
                Ok(mut raw_hand) => {
                    if is_blast_src
                        && raw_hand.room == pd_model::Room::Poker888
                        && raw_hand.format == pd_model::GameFormat::Mtt
                    {
                        raw_hand.format = pd_model::GameFormat::BlastSpin;
                    }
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
                    quarantined.push((
                        pd_parsers::detect_room_hint(&raw_text).to_string(),
                        snippet,
                        reason,
                    ));
                }
            }
        }
        db.append_upload_chunk(upload_id, canonical, quarantined)
            .map_err(|e| format!("append_upload_chunk failed: {e}"))?;
        Ok(())
    };

    let stream_res = stream_hands_from_path_with_cancel(path, cancel, |src, raw| {
        if flush_err.is_some() || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            raw_blocks.clear();
            blast_hints.clear();
            return;
        }
        blast_hints.push(pd_parsers::has_blast_source_hint(&src));
        raw_blocks.push(raw);
        if raw_blocks.len() >= FFI_IMPORT_BATCH_HANDS {
            if let Err(e) = flush_batch(db, &mut raw_blocks, &mut blast_hints, &mut raw_blocks_seen) {
                raw_blocks.clear();
                blast_hints.clear();
                flush_err = Some(e);
            }
        }
    });

    if let Err(e) = stream_res {
        let _ = db.cancel_streaming_upload(upload_id, true);
        if e.kind() == std::io::ErrorKind::Interrupted {
            return Err("import cancelled".to_string());
        }
        return Err(format!("failed reading {}: {e}", path.display()));
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        let _ = db.cancel_streaming_upload(upload_id, true);
        return Err("import cancelled".to_string());
    }
    if let Some(err) = flush_err {
        let _ = db.cancel_streaming_upload(upload_id, true);
        return Err(err);
    }
    if let Err(err) = flush_batch(db, &mut raw_blocks, &mut blast_hints, &mut raw_blocks_seen) {
        let _ = db.cancel_streaming_upload(upload_id, true);
        return Err(err);
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        let _ = db.cancel_streaming_upload(upload_id, true);
        return Err("import cancelled".to_string());
    }

    let receipt = match db.finish_streaming_upload(upload_id) {
        Ok(r) => r,
        Err(e) => {
            let _ = db.cancel_streaming_upload(upload_id, true);
            return Err(format!("finish_streaming_upload failed: {e}"));
        }
    };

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
