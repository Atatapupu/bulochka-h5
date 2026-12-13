//! Chronological merge for overlapping imports. Keep a bounded number of hand
//! deltas in flight, even when a chain of overlaps spans an entire database.
use super::{ApiError, ApiResult, AtomicBool, Ordering};
use std::cmp::Reverse;
use std::collections::{binary_heap::PeekMut, BinaryHeap, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const BLOCK_ROWS: usize = 1024;
const SPOOL_BYTES: usize = 16 << 20;
const MAX_MERGE_FANIN: usize = 128;

fn io_error(e: std::io::Error) -> ApiError {
    ApiError::internal(format!("temporary graph storage: {e}"))
}

fn create_spool(spool_dir: Option<&Path>) -> tempfile::SpooledTempFile {
    match spool_dir.filter(|p| p.is_dir()) {
        Some(dir) => tempfile::spooled_tempfile_in(SPOOL_BYTES, dir),
        None => tempfile::spooled_tempfile(SPOOL_BYTES),
    }
}

fn check_cancelled(cancel: &AtomicBool) -> ApiResult<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("player graph cancelled by client"));
    }
    Ok(())
}

/// Queue just one key per sorted run. A run may be a single in-memory
/// segment or a sequence of blocks read from the temporary spool.
fn merge_runs<T>(
    mut runs: Vec<Vec<T>>,
    key: impl Fn(&T) -> (i64, u64),
    mut emit: impl FnMut(&T) -> ApiResult<()>,
    mut refill: impl FnMut(usize, &mut Vec<T>) -> ApiResult<()>,
) -> ApiResult<()> {
    if runs.len() == 1 {
        let run = &mut runs[0];
        loop {
            if run.is_empty() {
                refill(0, run)?;
                if run.is_empty() {
                    break;
                }
            }
            for row in run.iter() {
                emit(row)?;
            }
            run.clear();
        }
        return Ok(());
    }
    let mut heads = BinaryHeap::with_capacity(runs.len());
    for (i, run) in runs.iter_mut().enumerate() {
        if run.is_empty() {
            refill(i, run)?;
        }
        if let Some(first) = run.first() {
            heads.push(Reverse((key(first), i, 0usize)));
        }
    }
    while let Some(mut head) = heads.peek_mut() {
        let Reverse((_, i, pos)) = *head;
        let run = &mut runs[i];
        emit(&run[pos])?;
        let mut next = pos + 1;
        if next == run.len() {
            run.clear();
            refill(i, run)?;
            next = 0;
        }
        if let Some(row) = run.get(next) {
            *head = Reverse((key(row), i, next));
        } else {
            PeekMut::pop(head);
        }
    }
    Ok(())
}

fn refill_spooled_block<T: bytemuck::Pod>(
    spool: &mut tempfile::SpooledTempFile,
    blocks: &mut [VecDeque<(u64, usize, usize)>],
    decoder: &mut zstd::bulk::Decompressor<'_>,
    data: &mut Vec<u8>,
    idx: usize,
    rows: &mut Vec<T>,
    cancel: &AtomicBool,
) -> ApiResult<()> {
    check_cancelled(cancel)?;
    if let Some((offset, len, count)) = blocks.get_mut(idx).and_then(VecDeque::pop_front) {
        spool.seek(SeekFrom::Start(offset)).map_err(io_error)?;
        data.resize(len, 0);
        spool.read_exact(data).map_err(io_error)?;
        rows.resize(count, T::zeroed());
        let bytes: &mut [u8] = bytemuck::cast_slice_mut(rows);
        let n = decoder
            .decompress_to_buffer(data, bytes)
            .map_err(io_error)?;
        if n != bytes.len() {
            return Err(ApiError::internal("truncated graph block"));
        }
    }
    Ok(())
}

pub(super) fn merge_cluster<T: bytemuck::Pod>(
    indices: &[usize],
    hands: impl Fn(usize) -> u64,
    budget: u64,
    spool_dir: Option<&Path>,
    evaluate: impl Fn(&[usize]) -> ApiResult<Vec<Vec<T>>>,
    key: impl Fn(&T) -> (i64, u64) + Copy,
    emit: impl FnMut(&T),
    cancel: &AtomicBool,
) -> ApiResult<()> {
    merge_cluster_with_fanin(
        indices,
        hands,
        budget,
        spool_dir,
        MAX_MERGE_FANIN,
        evaluate,
        key,
        emit,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn merge_cluster_with_fanin<T: bytemuck::Pod>(
    indices: &[usize],
    hands: impl Fn(usize) -> u64,
    budget: u64,
    spool_dir: Option<&Path>,
    max_fanin: usize,
    evaluate: impl Fn(&[usize]) -> ApiResult<Vec<Vec<T>>>,
    key: impl Fn(&T) -> (i64, u64) + Copy,
    mut emit: impl FnMut(&T),
    cancel: &AtomicBool,
) -> ApiResult<()> {
    let max_fanin = max_fanin.max(2);
    // The limit bounds evaluation batches, never the sort order. Equal
    // timestamps in adjacent batches still need the hand UID tie-breaker.
    check_cancelled(cancel)?;
    let mut start = 0;
    let mut count = 0u64;
    let mut batches = Vec::new();
    for (end, &si) in indices.iter().enumerate() {
        let n = hands(si);
        if end > start && count.saturating_add(n) > budget {
            batches.push((&indices[start..end], count));
            start = end;
            count = 0;
        }
        count = count.saturating_add(n);
    }
    let output = |row: &T| {
        // In-memory merges have no block refills to poll for cancellation.
        check_cancelled(cancel)?;
        emit(row);
        Ok(())
    };
    if batches.is_empty() {
        return merge_runs(evaluate(indices)?, key, output, |_, _| Ok(()));
    }
    batches.push((&indices[start..], count));

    // Leave one batch in its original sorted vectors when the final merge
    // can fit it alongside one decoded block per spooled run (bounded by max_fanin).
    let final_spooled_runs = (batches.len() - 1).min(max_fanin);
    let refill_rows = (final_spooled_runs as u64).saturating_mul(BLOCK_ROWS as u64);
    let keep = batches
        .iter()
        .enumerate()
        .filter(|(_, (_, rows))| rows.saturating_add(refill_rows) <= budget)
        .max_by_key(|(_, (_, rows))| *rows)
        .map(|(i, _)| i);
    let resident = keep.map(|i| batches.remove(i).0);

    // Spool in DB-adjacent `.tmp_graph` (when writable) so large clusters do not exhaust C: %TEMP%.
    let mut spool = create_spool(spool_dir);
    let mut blocks = Vec::with_capacity(batches.len());
    let mut compressor = zstd::bulk::Compressor::new(1).map_err(io_error)?;
    let mut block = Vec::with_capacity(BLOCK_ROWS);
    let mut offset = 0u64;
    for (batch, _) in batches {
        check_cancelled(cancel)?;
        let mut run = VecDeque::new();
        let mut flush = |rows: &mut Vec<T>| -> ApiResult<()> {
            check_cancelled(cancel)?;
            let data = compressor
                .compress(bytemuck::cast_slice(rows))
                .map_err(io_error)?;
            spool.write_all(&data).map_err(io_error)?;
            run.push_back((offset, data.len(), rows.len()));
            offset += data.len() as u64;
            rows.clear();
            Ok(())
        };
        merge_runs(
            evaluate(batch)?,
            key,
            |row| {
                block.push(*row);
                if block.len() == BLOCK_ROWS {
                    flush(&mut block)?;
                }
                Ok(())
            },
            |_, _| Ok(()),
        )?;
        if !block.is_empty() {
            flush(&mut block)?;
        }
        if !run.is_empty() {
            blocks.push(run);
        }
    }

    let mut decoder = zstd::bulk::Decompressor::new().map_err(io_error)?;
    let mut data = Vec::new();

    // Multi-pass k-way merge whenever run fan-in exceeds MAX_MERGE_FANIN (caps decode buffer RAM).
    while blocks.len() > max_fanin {
        check_cancelled(cancel)?;
        let mut next_spool = create_spool(spool_dir);
        let mut next_blocks = Vec::with_capacity(blocks.len().div_ceil(max_fanin));
        let mut next_offset = 0u64;
        for chunk in blocks.chunks_mut(max_fanin) {
            check_cancelled(cancel)?;
            let mut merged_run = VecDeque::new();
            let sub_runs = vec![Vec::new(); chunk.len()];
            let mut flush_out = |rows: &mut Vec<T>| -> ApiResult<()> {
                check_cancelled(cancel)?;
                let compressed = compressor
                    .compress(bytemuck::cast_slice(rows))
                    .map_err(io_error)?;
                next_spool.write_all(&compressed).map_err(io_error)?;
                merged_run.push_back((next_offset, compressed.len(), rows.len()));
                next_offset += compressed.len() as u64;
                rows.clear();
                Ok(())
            };
            merge_runs(
                sub_runs,
                key,
                |row| {
                    block.push(*row);
                    if block.len() == BLOCK_ROWS {
                        flush_out(&mut block)?;
                    }
                    Ok(())
                },
                |i, rows| refill_spooled_block(&mut spool, chunk, &mut decoder, &mut data, i, rows, cancel),
            )?;
            if !block.is_empty() {
                flush_out(&mut block)?;
            }
            if !merged_run.is_empty() {
                next_blocks.push(merged_run);
            }
        }
        spool = next_spool;
        blocks = next_blocks;
    }

    drop(block);
    drop(compressor);
    let mut runs = vec![Vec::new(); blocks.len()];
    if let Some(batch) = resident {
        check_cancelled(cancel)?;
        runs.extend(evaluate(batch)?);
    }
    merge_runs(runs, key, output, |i, rows| {
        refill_spooled_block(&mut spool, &mut blocks, &mut decoder, &mut data, i, rows, cancel)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_merge_preserves_chronology_and_uid_tiebreaks() {
        for count in [0, 1, 2, 17, 37] {
            let segments: Vec<Vec<_>> = (0..count)
                .map(|i| (0..i * 95).map(|j| [j / 4, j * 64 + i]).collect())
                .collect();
            let mut expected: Vec<_> = segments.iter().flatten().copied().collect();
            expected.sort_unstable();
            let indices = (0..segments.len()).collect::<Vec<_>>();
            for budget in [1, 4096, 800_000] {
                let mut actual = Vec::new();
                merge_cluster(
                    &indices,
                    |i| segments[i].len() as u64,
                    budget,
                    None,
                    |batch| Ok(batch.iter().map(|&i| segments[i].clone()).collect()),
                    |p: &[u64; 2]| (p[0] as i64 - 1, p[1]),
                    |p| actual.push(*p),
                    &AtomicBool::new(false),
                )
                .unwrap();
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn graph_merge_keeps_only_a_batch_that_fits_with_the_refill_buffers() {
        use std::cell::RefCell;
        // The two batches sum to more than the budget. The larger one can
        // stay in memory only once there is space for a 1024-row refill.
        for (budget, expected_order) in [(4_000, [0, 1]), (5_000, [1, 0])] {
            let visits = RefCell::new(Vec::new());
            let mut output = Vec::new();
            merge_cluster(
                &[0, 1],
                |si| [3_900, 3_000][si],
                budget,
                None,
                |ids| {
                    visits.borrow_mut().push(ids[0]);
                    // One segment lost every row to the hand filter.
                    Ok(vec![if ids[0] == 0 { vec![1u64, 3] } else { vec![] }])
                },
                |&n| (0, n),
                |&n| output.push(n),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(*visits.borrow(), expected_order);
            assert_eq!(output, [1, 3]);
        }
    }

    #[test]
    fn graph_merge_interleaves_resident_segments_with_multiple_refills() {
        let mut output = Vec::new();
        merge_cluster(
            &[0, 1, 2],
            |_| 2_000,
            5_100,
            None,
            |ids| {
                Ok(ids
                    .iter()
                    .map(|&id| (0..2_000u64).map(|j| 3 * j + id as u64).collect())
                    .collect())
            },
            |&n| ((n / 3) as i64, n),
            |&n| output.push(n),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(output.into_iter().eq(0..6_000));
    }

    #[test]
    fn graph_merge_honors_cancellation_during_in_memory_output() {
        let cancel = AtomicBool::new(false);
        let mut output = Vec::new();
        let result = merge_cluster(
            &[0, 1],
            |_| 2,
            4,
            None,
            |_| Ok(vec![vec![1u64, 3], vec![2, 4]]),
            |&n| (0, n),
            |&n| {
                output.push(n);
                cancel.store(true, Ordering::Relaxed);
            },
            &cancel,
        );
        assert_eq!(result.unwrap_err().code, "CANCELLED");
        assert_eq!(output, [1]);
    }

    #[test]
    fn graph_merge_stops_before_evaluating_another_batch() {
        let cancel = AtomicBool::new(false);
        let result = merge_cluster(
            &[1, 2, 3],
            |_| 800_000,
            800_000,
            None,
            |ids| {
                assert_eq!(ids, [1]);
                cancel.store(true, Ordering::Relaxed);
                Ok(vec![vec![1u64]])
            },
            |&n| (0, n),
            |_| panic!("cancelled batch was emitted"),
            &cancel,
        );
        assert_eq!(result.unwrap_err().code, "CANCELLED");
    }

    #[test]
    fn graph_merge_multipass_fanin_preserves_order_and_uses_custom_spool_dir() {
        let tmp_dir = std::env::temp_dir().join(format!("pd_graph_fanin_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let segments: Vec<Vec<[u64; 2]>> = (0..11usize)
            .map(|i| (0..120usize).map(|j| [(j * 11 + i) as u64 / 5, (j * 11 + i) as u64]).collect())
            .collect();
        let mut expected: Vec<[u64; 2]> = segments.iter().flatten().copied().collect();
        expected.sort_unstable();
        let indices: Vec<usize> = (0..segments.len()).collect();
        let mut actual = Vec::new();
        // Force 11 separate batches with max_fanin = 3 (11 -> 4 -> 2 -> final merge)
        merge_cluster_with_fanin(
            &indices,
            |_| 120,
            120,
            Some(&tmp_dir),
            3,
            |batch| Ok(batch.iter().map(|&i| segments[i].clone()).collect()),
            |p: &[u64; 2]| (p[0] as i64, p[1]),
            |p| actual.push(*p),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(actual, expected);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
