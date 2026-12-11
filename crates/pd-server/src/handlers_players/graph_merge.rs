//! Chronological merge for overlapping imports. Keep a bounded number of hand
//! deltas in flight, even when a chain of overlaps spans an entire database.
use super::{ApiError, ApiResult, AtomicBool, Ordering};
use std::cmp::Reverse;
use std::collections::{binary_heap::PeekMut, BinaryHeap, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};

const BLOCK_ROWS: usize = 1024;
const SPOOL_BYTES: usize = 16 << 20;

fn io_error(e: std::io::Error) -> ApiError {
    ApiError::internal(format!("temporary graph storage: {e}"))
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

pub(super) fn merge_cluster<T: bytemuck::Pod>(
    indices: &[usize],
    hands: impl Fn(usize) -> u64,
    budget: u64,
    evaluate: impl Fn(&[usize]) -> ApiResult<Vec<Vec<T>>>,
    key: impl Fn(&T) -> (i64, u64) + Copy,
    mut emit: impl FnMut(&T),
    cancel: &AtomicBool,
) -> ApiResult<()> {
    // The limit bounds evaluation batches, never the sort order. Equal
    // timestamps in adjacent batches still need the hand UID tie-breaker.
    check_cancelled(cancel)?;
    let mut start = 0;
    let mut count = 0u64;
    let mut batches = Vec::new();
    for (end, &si) in indices.iter().enumerate() {
        let n = hands(si);
        if end > start && count.saturating_add(n) > budget {
            batches.push(&indices[start..end]);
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
    batches.push(&indices[start..]);

    // One anonymous spool per query, shared by all runs. Small filtered
    // results never touch disk. Only numeric deltas, no raw histories.
    let mut spool = tempfile::spooled_tempfile(SPOOL_BYTES);
    let mut blocks = Vec::with_capacity(batches.len());
    let mut compressor = zstd::bulk::Compressor::new(1).map_err(io_error)?;
    let mut block = Vec::with_capacity(BLOCK_ROWS);
    let mut offset = 0;
    for batch in batches {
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
    merge_runs(vec![Vec::new(); blocks.len()], key, output, |i, rows| {
        check_cancelled(cancel)?;
        if let Some((offset, len, count)) = blocks[i].pop_front() {
            spool.seek(SeekFrom::Start(offset)).map_err(io_error)?;
            data.resize(len, 0);
            spool.read_exact(&mut data).map_err(io_error)?;
            rows.resize(count, T::zeroed());
            let bytes: &mut [u8] = bytemuck::cast_slice_mut(rows);
            let n = decoder
                .decompress_to_buffer(&data, bytes)
                .map_err(io_error)?;
            if n != bytes.len() {
                return Err(ApiError::internal("truncated graph block"));
            }
        }
        Ok(())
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
    fn graph_merge_honors_cancellation_during_in_memory_output() {
        let cancel = AtomicBool::new(false);
        let mut output = Vec::new();
        let result = merge_cluster(
            &[0, 1],
            |_| 2,
            4,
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
}
