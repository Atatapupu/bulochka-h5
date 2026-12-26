//! High-throughput parallel streaming hand-history importer shared by `pd-server`
//! (sync & async HTTP jobs) and `pd-cli` (`pokerdesk import`).
//!
//! Guarantees:
//! - **All-in EV is ALWAYS ON** during import (zero toggle to disable EV).
//! - Supports plain text (`.txt`, `.xml`, `.hh`, `.log`), `.gz`, `.zip` (including nested `.zip`),
//!   and `.rar` / `.7z` archives (auto-detecting `7-Zip` -> `UnRAR` -> Windows 11 `bsdtar`,
//!   with self-cleaning temp directories and nested `.zip` support). Never silently treats
//!   binary `.rar`/`.7z` files as plain text!
//! - **Multi-threaded cold-disk file reading + parsing:** up to `threads` workers open, read
//!   (`FILE_FLAG_SEQUENTIAL_SCAN` on Windows), split, parse, verify, compute All-in EV, and
//!   enrich hands in parallel, coalescing into bounded [`IMPORT_CHUNK_HANDS`] (50,000)-hand
//!   segments while keeping peak RAM `< 500 MB` even on 100 GB+ archives.
//! - Real-time lock-free progress, explicit phase (`scanning` / `extracting` / `importing` /
//!   `finishing`), live rolling speed (`instant_hands_per_sec`), average speed, and warnings.

use crate::dto::strip_windows_unc_prefix_str;
use flate2::read::MultiGzDecoder;
use pd_equity::{classify::enrich_hand, compute_allin_ev_in_place};
use pd_model::{
    canonicalize_and_verify, compute_hand_dedup_key, compute_tournament_hash, hand_flags,
    CanonicalHand, GameFormat, QuarantineReason, Room,
};
use pd_parsers::archive::{
    extract_external_archive_to_dir, is_7z_archive_name, is_external_archive_name,
    split_hands_and_summaries_stream, stream_hands_and_summaries_from_7z_reader_with_cancel,
    stream_hands_and_summaries_from_zip_gz_reader_in_dir,
    stream_hands_and_summaries_from_zip_reader_in_dir,
};
use pd_parsers::tournament_meta::{
    extract_tournament_title_from_raw, parse_ps_winner_summary, ParsedTournamentSummary,
};
use pd_storage::{seat_exposed_bit, DedupReadHandle, HiddenSeats, TournamentSummaryRecord};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

#[cfg(windows)]
const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;

/// Bounded hands per streaming chunk on high-RAM machines (32+ GiB).
/// Lower-RAM machines (<= 16 GiB) automatically use 25,000 hands/chunk via `effective_import_chunk_hands()`.
pub const IMPORT_CHUNK_HANDS: usize = 50_000;

/// Worker local mini-batch flushed into the bounded channel (512 keeps pipeline saturated with 4x lower RAM).
const WORKER_LOCAL_BATCH_HANDS: usize = 512;

/// Files up to this size are read into a worker-reused buffer in one sequential read.
const SMALL_TEXT_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum retained capacity for each worker's reusable file read buffer.
const MAX_RETAINED_READ_BUF_BYTES: usize = 1 * 1024 * 1024;

/// Maximum concurrent `.rar` extractions to avoid temp disk thrashing.
const MAX_CONCURRENT_EXTRACTIONS: usize = 2;

/// Maximum concurrent pure-Rust `.7z` LZMA2 decoders (caps solid-dictionary RAM).
const MAX_CONCURRENT_7Z_DECODERS: usize = 2;

/// Explicit 4 MiB stack for import worker threads (prevents Windows 1 MiB default stack overflow
/// on deeply nested `.zip` / `.7z` LZMA2 archive streams).
const IMPORT_WORKER_STACK_BYTES: usize = 4 * 1024 * 1024;

/// Per-database temporary folder used ONLY for external `.rar` extraction so imports into a
/// database on drive `D:` / `E:` NEVER consume gigabytes on system drive `C:`.
pub const DB_IMPORT_TMP_DIR: &str = ".import_tmp";

/// RAII guard that removes `<db_path>/.import_tmp` unconditionally on finish, cancel, or error.
pub struct DbImportTmpGuard(PathBuf);

impl DbImportTmpGuard {
    pub fn for_db(db_path: &Path) -> Self {
        let dir = db_path.join(DB_IMPORT_TMP_DIR);
        let _ = fs::remove_dir_all(&dir);
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for DbImportTmpGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Immediately removes any leftover `<db_path>/.import_tmp` directory left behind by a prior crash.
pub fn cleanup_db_import_tmp(db_path: &Path) {
    let dir = db_path.join(DB_IMPORT_TMP_DIR);
    if dir.exists() {
        let _ = fs::remove_dir_all(&dir);
    }
}

struct AtomicSlotGuard<'a>(&'a AtomicUsize);

impl Drop for AtomicSlotGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

fn acquire_bounded_slot<'a>(
    counter: &'a AtomicUsize,
    limit: usize,
    cancel: &AtomicBool,
) -> Option<AtomicSlotGuard<'a>> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let cur = counter.load(Ordering::Acquire);
        if cur < limit
            && counter
                .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            return Some(AtomicSlotGuard(counter));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Best-effort cleanup of orphaned `%TEMP%\h2n5_extract_*` / `h2n5_nested_*` / `h2n5_ext_err_*`
/// entries left behind by prior versions or crashed processes (reclaims disk `C:` space on startup).
pub fn cleanup_orphaned_extract_temps() {
    let temp = std::env::temp_dir();
    let Ok(rd) = fs::read_dir(&temp) else {
        return;
    };
    let my_pid = std::process::id();
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(300))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rest = name_str
            .strip_prefix("h2n5_extract_")
            .or_else(|| name_str.strip_prefix("h2n5_nested_"))
            .or_else(|| name_str.strip_prefix("h2n5_ext_err_"));
        let Some(rest) = rest else {
            continue;
        };
        let owner_pid: Option<u32> = rest.split('_').next().and_then(|s| s.parse().ok());
        if owner_pid == Some(my_pid) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if modified < cutoff {
            let p = entry.path();
            if meta.is_dir() {
                let _ = fs::remove_dir_all(p);
            } else {
                let _ = fs::remove_file(p);
            }
        }
    }
}

/// Query total host physical RAM in MiB on Windows (zero extra dependencies).
#[cfg(windows)]
pub fn host_total_memory_mb() -> Option<u64> {
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut st = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    let ok = unsafe { GlobalMemoryStatusEx(&mut st) };
    if ok != 0 && st.ull_total_phys > 0 {
        Some(st.ull_total_phys / (1024 * 1024))
    } else {
        None
    }
}

#[cfg(not(windows))]
pub fn host_total_memory_mb() -> Option<u64> {
    None
}

/// Adaptive chunk size based on host physical RAM (25k hands on <=16 GiB PCs, 50k on 32+ GiB PCs).
pub fn effective_import_chunk_hands() -> usize {
    match host_total_memory_mb() {
        Some(mb) if mb <= 18_000 => 25_000,
        _ => IMPORT_CHUNK_HANDS,
    }
}

/// Adaptive default parallel worker threads bounded by BOTH CPU cores and host physical RAM.
pub fn default_import_threads() -> usize {
    let cpu_cap = std::thread::available_parallelism()
        .map(|n| ((n.get() * 2) / 3).clamp(4, 12))
        .unwrap_or(4);
    let ram_cap = match host_total_memory_mb() {
        Some(mb) if mb <= 9_000 => 4,
        Some(mb) if mb <= 18_000 => 8,
        _ => 12,
    };
    cpu_cap.min(ram_cap).max(2)
}

/// Maximum parallel worker threads allowed for streaming import.
pub fn max_import_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(6, 20))
        .unwrap_or(8)
}

fn spawn_worker_scoped<'scope, 'env, F, T>(
    s: &'scope std::thread::Scope<'scope, 'env>,
    name: &str,
    f: F,
) -> std::thread::ScopedJoinHandle<'scope, T>
where
    F: FnOnce() -> T + Send + 'scope,
    T: Send + 'scope,
{
    std::thread::Builder::new()
        .name(name.to_string())
        .stack_size(IMPORT_WORKER_STACK_BYTES)
        .spawn_scoped(s, f)
        .expect("spawn scoped import worker")
}

fn panic_payload_to_string(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

pub fn clamp_import_threads(threads: Option<usize>) -> usize {
    threads
        .unwrap_or_else(default_import_threads)
        .clamp(1, max_import_threads())
}

pub fn snippet_for_quarantine(raw: &str) -> String {
    const MAX_LEN: usize = 4096;
    if raw.len() <= MAX_LEN {
        raw.to_string()
    } else {
        let mut end = MAX_LEN;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...[truncated]", &raw[..end])
    }
}

fn open_sequential_fast(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        opts.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
    }
    opts.open(path)
}

fn is_skippable_file_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("__macosx") || lower.ends_with(".ds_store") {
        return true;
    }
    matches!(
        Path::new(&lower).extension().and_then(|e| e.to_str()),
        Some(
            "json"
                | "db"
                | "sqlite"
                | "sqlite-wal"
                | "sqlite-shm"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "bmp"
                | "webp"
                | "ico"
                | "svg"
                | "pdf"
                | "exe"
                | "dll"
                | "bin"
                | "dat"
                | "bak"
                | "tmp"
                | "idx"
                | "zst"
                | "pddb"
                | "h2n"
                | "pt4"
                | "hm3"
                | "xlsx"
                | "xls"
                | "docx"
                | "doc"
                | "ppt"
                | "pptx"
                | "msi"
                | "cab"
                | "iso"
                | "dmg"
                | "pdb"
                | "obj"
                | "lib"
                | "so"
                | "dylib"
                | "mkv"
                | "mp4"
                | "avi"
                | "mov"
                | "webm"
                | "mp3"
                | "wav"
                | "ttf"
                | "otf"
                | "woff"
                | "woff2"
                | "lock"
        )
    )
}

/// Deterministically discovers all candidate hand-history files (single files, directories,
/// symlinks, `.gz`, `.zip`, `.rar`, `.7z`) using `DirEntry::file_type()` / `DirEntry::metadata()`
/// (zero extra per-file syscalls on Windows NTFS/USB SSD!).
pub fn discover_import_files(paths: &[PathBuf]) -> io::Result<(Vec<(PathBuf, u64)>, u64)> {
    discover_import_files_cancellable(paths, None)
}

pub fn discover_import_files_cancellable(
    paths: &[PathBuf],
    cancel: Option<&AtomicBool>,
) -> io::Result<(Vec<(PathBuf, u64)>, u64)> {
    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    let mut total_bytes: u64 = 0;

    for root in paths {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
        }
        let root_meta = fs::metadata(root).map_err(|_| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("import path not found: {}", root.display()),
            )
        })?;
        if root_meta.is_file() {
            let len = root_meta.len();
            total_bytes = total_bytes.saturating_add(len);
            files.push((root.clone(), len));
            continue;
        }
        if !root_meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("import path not found: {}", root.display()),
            ));
        }

        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
            }
            let rd = fs::read_dir(&dir)?;
            let mut subdirs: Vec<PathBuf> = Vec::new();
            let mut dir_files: Vec<(PathBuf, u64)> = Vec::new();
            for entry in rd.flatten() {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
                }
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                let p = entry.path();
                if ft.is_dir() {
                    subdirs.push(p);
                } else if ft.is_file() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if !is_skippable_file_name(&name_str) {
                        // On Windows `entry.metadata()` reads cached `WIN32_FIND_DATA` (no extra open!).
                        let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        total_bytes = total_bytes.saturating_add(len);
                        dir_files.push((p, len));
                    }
                } else if ft.is_symlink() {
                    if let Ok(meta) = fs::metadata(&p) {
                        if meta.is_dir() {
                            subdirs.push(p);
                        } else if meta.is_file() {
                            let name = entry.file_name();
                            let name_str = name.to_string_lossy();
                            if !is_skippable_file_name(&name_str) {
                                let len = meta.len();
                                total_bytes = total_bytes.saturating_add(len);
                                dir_files.push((p, len));
                            }
                        }
                    }
                }
            }
            subdirs.sort();
            dir_files.sort_by(|a, b| a.0.cmp(&b.0));
            files.extend(dir_files);
            // Push subdirectories in reverse order so pop() visits them in sorted ascending order.
            for sd in subdirs.into_iter().rev() {
                stack.push(sd);
            }
        }
    }

    Ok((files, total_bytes))
}

/// Computes exact total on-disk bytes of a `.pddb` directory without holding any DB lock
/// (excludes transient `.import_tmp` extraction scratch so DB size never spikes during `.rar` import).
pub fn dir_size_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if entry.file_name() == DB_IMPORT_TMP_DIR {
                    continue;
                }
                stack.push(entry.path());
            } else if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// `Read` adapter that tracks bytes read (capped at `file_limit`) via lock-free `fetch_add`
/// and aborts immediately when `cancel` is triggered.
struct CountingCancelReader<R: Read> {
    inner: R,
    bytes_read_total: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    file_counted: Arc<AtomicU64>,
    file_limit: u64,
}

impl<R: Read> CountingCancelReader<R> {
    fn new(
        inner: R,
        bytes_read_total: Arc<AtomicU64>,
        cancel: Arc<AtomicBool>,
        file_counted: Arc<AtomicU64>,
        file_limit: u64,
    ) -> Self {
        Self {
            inner,
            bytes_read_total,
            cancel,
            file_counted,
            file_limit,
        }
    }
}

impl<R: Read> Read for CountingCancelReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            let prev = self.file_counted.load(Ordering::Relaxed);
            if prev < self.file_limit {
                let rem = self.file_limit - prev;
                let add = (n as u64).min(rem);
                self.file_counted.store(prev + add, Ordering::Relaxed);
                self.bytes_read_total.fetch_add(add, Ordering::Relaxed);
            }
        }
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for CountingCancelReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
        }
        self.inner.seek(pos)
    }
}

enum WorkerHandOutcome {
    Canonical(CanonicalHand),
    FastDeduped(&'static str),
    Quarantined((String, String, QuarantineReason)),
}

/// Parse, optionally fast-skip guaranteed live duplicates BEFORE verify/EV/enrich,
/// otherwise canonicalize, compute All-in EV (ALWAYS ON), and enrich one raw hand text.
/// Wrapped in `catch_unwind` so a single malformed hand can NEVER crash a multi-million-hand import.
#[inline]
fn process_one_raw_hand_with_dedup_and_obs(
    raw_text: &str,
    store_raw_text: bool,
    dedup: Option<&DedupReadHandle>,
    source_hint: pd_parsers::SourceFormatHint,
    observer: Option<&dyn ImportLiveObserver>,
    rename_gg_hero: bool,
) -> WorkerHandOutcome {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match pd_parsers::parse_hand_auto(raw_text) {
            Ok(mut raw_hand) => {
                pd_parsers::apply_source_hint_kind(source_hint, &mut raw_hand);
                if let Some(obs) = observer {
                    if raw_hand.room == Room::PokerStars
                        && raw_text.contains(" wins the tournament and receives ")
                    {
                        if let Some(ref tid) = raw_hand.tournament_id {
                            let hero_name = raw_hand
                                .seats
                                .iter()
                                .find(|s| s.is_hero)
                                .map(|s| s.player_name.clone());
                            let title = extract_tournament_title_from_raw(raw_hand.room, raw_text)
                                .unwrap_or_default();
                            if let Some(sum) = parse_ps_winner_summary(
                                raw_text,
                                raw_hand.room,
                                tid,
                                &title,
                                raw_hand.buyin_cents,
                                raw_hand.buyin_currency as u8,
                                raw_hand.format,
                                hero_name.as_deref(),
                                raw_hand.timestamp_utc,
                            ) {
                                obs.on_tournament_summary(sum);
                            }
                        }
                    }
                }
                if let Some(prefilter) = dedup {
                    if !raw_hand.room_hand_id.is_empty() {
                        let dkey = compute_hand_dedup_key(raw_hand.room, &raw_hand.room_hand_id);
                        let mut incoming_any_mask: u64 = 0;
                        for s in &raw_hand.seats {
                            if !s.hole_cards.is_empty() {
                                incoming_any_mask |= seat_exposed_bit(s.seat_no);
                            }
                        }
                        let has_named_gg_hero = raw_hand.room == Room::GGPoker
                            && raw_hand.seats.iter().any(|s| {
                                s.is_hero
                                    && !s.player_name.is_empty()
                                    && (rename_gg_hero
                                        || !s.player_name.eq_ignore_ascii_case("hero"))
                            });
                        if !has_named_gg_hero
                            && prefilter.can_fast_skip_duplicate(dkey, incoming_any_mask)
                        {
                            return WorkerHandOutcome::FastDeduped(raw_hand.room.as_str());
                        }
                    }
                }
                let room_hint = raw_hand.room.as_str().to_string();
                match canonicalize_and_verify(raw_hand, 0, 0) {
                    Ok(mut ch) => {
                        // All-in EV is ALWAYS computed during import.
                        let _ = compute_allin_ev_in_place(&mut ch);
                        enrich_hand(&mut ch);
                        if !store_raw_text {
                            ch.raw_text = String::new();
                        }
                        WorkerHandOutcome::Canonical(ch)
                    }
                    Err(reason) => WorkerHandOutcome::Quarantined((
                        room_hint,
                        snippet_for_quarantine(raw_text),
                        reason,
                    )),
                }
            }
            Err(reason) => WorkerHandOutcome::Quarantined((
                pd_parsers::detect_room_hint(raw_text).to_string(),
                snippet_for_quarantine(raw_text),
                reason,
            )),
        }
    }));

    match outcome {
        Ok(res) => res,
        Err(payload) => WorkerHandOutcome::Quarantined((
            "panic".to_string(),
            snippet_for_quarantine(raw_text),
            QuarantineReason::ParseError(format!(
                "internal parser panic: {}",
                panic_payload_to_string(payload)
            )),
        )),
    }
}

/// Processes a bounded chunk of raw hand texts in parallel on `1..=max_import_threads()` workers:
/// `parse_hand_auto` -> `canonicalize_and_verify` -> `compute_allin_ev` (ALWAYS ON) -> `enrich_hand`.
/// Immediately drops raw input strings before returning so peak RAM stays flat.
pub fn process_hand_chunk(
    raw_chunk: Vec<String>,
    store_raw_text: bool,
    threads: usize,
) -> (Vec<CanonicalHand>, Vec<(String, String, QuarantineReason)>) {
    process_hand_chunk_with_progress(raw_chunk, store_raw_text, threads, None)
}

pub fn process_hand_chunk_with_progress(
    raw_chunk: Vec<String>,
    store_raw_text: bool,
    threads: usize,
    live_hands: Option<Arc<AtomicU64>>,
) -> (Vec<CanonicalHand>, Vec<(String, String, QuarantineReason)>) {
    let (ok, q, _, _) = process_hand_chunk_full(
        raw_chunk,
        store_raw_text,
        threads,
        live_hands,
        None,
        None,
        None,
        None,
        pd_parsers::SourceFormatHint::None,
        None,
        false,
    );
    (ok, q)
}

#[allow(clippy::too_many_arguments)]
fn process_hand_chunk_full(
    raw_chunk: Vec<String>,
    store_raw_text: bool,
    threads: usize,
    live_hands: Option<Arc<AtomicU64>>,
    fast_deduped: Option<Arc<AtomicU64>>,
    dedup: Option<Arc<DedupReadHandle>>,
    cancel: Option<Arc<AtomicBool>>,
    source_hints: Option<&[pd_parsers::SourceFormatHint]>,
    default_hint: pd_parsers::SourceFormatHint,
    observer: Option<&dyn ImportLiveObserver>,
    rename_gg_hero: bool,
) -> (
    Vec<CanonicalHand>,
    Vec<(String, String, QuarantineReason)>,
    u64,
    BTreeSet<String>,
) {
    let n = raw_chunk.len();
    if n == 0 {
        return (Vec::new(), Vec::new(), 0, BTreeSet::new());
    }
    let worker_count = threads.clamp(1, max_import_threads());

    let process_slice = |slice: &[String],
                         slice_hints: Option<&[pd_parsers::SourceFormatHint]>,
                         counter: Option<Arc<AtomicU64>>,
                         fd_counter: Option<Arc<AtomicU64>>,
                         dedup_ref: Option<Arc<DedupReadHandle>>,
                         cancel_ref: Option<Arc<AtomicBool>>,
                         obs_ref: Option<&dyn ImportLiveObserver>| {
        let mut canonical: Vec<CanonicalHand> = Vec::new();
        let mut quarantined: Vec<(String, String, QuarantineReason)> = Vec::new();
        let mut local_done: u64 = 0;
        let mut local_fd: u64 = 0;
        let mut total_fd: u64 = 0;
        let mut fd_rooms: BTreeSet<&'static str> = BTreeSet::new();
        let prefilter = dedup_ref.as_deref();
        for (i, raw_text) in slice.iter().enumerate() {
            if cancel_ref
                .as_ref()
                .is_some_and(|c| c.load(Ordering::Relaxed))
            {
                break;
            }
            let source_hint = slice_hints
                .and_then(|h| h.get(i).copied())
                .unwrap_or(default_hint);
            match process_one_raw_hand_with_dedup_and_obs(
                raw_text,
                store_raw_text,
                prefilter,
                source_hint,
                obs_ref,
                rename_gg_hero,
            ) {
                WorkerHandOutcome::Canonical(ch) => {
                    canonical.push(ch);
                    local_done += 1;
                }
                WorkerHandOutcome::FastDeduped(r) => {
                    local_fd += 1;
                    total_fd += 1;
                    fd_rooms.insert(r);
                    local_done += 1;
                }
                WorkerHandOutcome::Quarantined(q) => quarantined.push(q),
            }
            if local_done >= 128 {
                if let Some(ref c) = counter {
                    c.fetch_add(local_done, Ordering::Relaxed);
                }
                if local_fd > 0 {
                    if let Some(ref fc) = fd_counter {
                        fc.fetch_add(local_fd, Ordering::Relaxed);
                    }
                    local_fd = 0;
                }
                local_done = 0;
            }
        }
        if local_done > 0 {
            if let Some(ref c) = counter {
                c.fetch_add(local_done, Ordering::Relaxed);
            }
        }
        if local_fd > 0 {
            if let Some(ref fc) = fd_counter {
                fc.fetch_add(local_fd, Ordering::Relaxed);
            }
        }
        (canonical, quarantined, total_fd, fd_rooms)
    };

    if n < 128 || worker_count == 1 {
        let (c, q, fd, rooms) = process_slice(
            &raw_chunk,
            source_hints,
            live_hands,
            fast_deduped,
            dedup,
            cancel,
            observer,
        );
        drop(raw_chunk);
        return (c, q, fd, rooms.into_iter().map(str::to_string).collect());
    }

    let chunk_len = n.div_ceil(worker_count);
    let results = std::thread::scope(|s| {
        let handles: Vec<_> = raw_chunk
            .chunks(chunk_len)
            .enumerate()
            .map(|(wi, sub)| {
                let start = wi * chunk_len;
                let sub_hints = source_hints.and_then(|h| h.get(start..start + sub.len()));
                let c = live_hands.clone();
                let fc = fast_deduped.clone();
                let dd = dedup.clone();
                let ca = cancel.clone();
                spawn_worker_scoped(s, &format!("pd-imp-c{wi}"), move || {
                    process_slice(sub, sub_hints, c, fc, dd, ca, observer)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| match h.join() {
                Ok(res) => res,
                Err(payload) => (
                    Vec::new(),
                    vec![(
                        "panic".to_string(),
                        String::new(),
                        QuarantineReason::ParseError(format!(
                            "import chunk worker panic: {}",
                            panic_payload_to_string(payload)
                        )),
                    )],
                    0u64,
                    BTreeSet::new(),
                ),
            })
            .collect::<Vec<_>>()
    });

    drop(raw_chunk);

    let total_ok: usize = results.iter().map(|(c, _, _, _)| c.len()).sum();
    let total_q: usize = results.iter().map(|(_, q, _, _)| q.len()).sum();
    let mut all_canonical = Vec::with_capacity(total_ok);
    let mut all_quarantined = Vec::with_capacity(total_q);
    let mut all_fd: u64 = 0;
    let mut all_rooms: BTreeSet<String> = BTreeSet::new();
    for (mut c, mut q, fd, rooms) in results {
        all_canonical.append(&mut c);
        all_quarantined.append(&mut q);
        all_fd += fd;
        for r in rooms {
            all_rooms.insert(r.to_string());
        }
    }
    (all_canonical, all_quarantined, all_fd, all_rooms)
}

/// Progress snapshot emitted after discovery, file transitions, and flushed chunks.
#[derive(Clone, Debug)]
pub struct StreamProgress {
    pub files_done: u64,
    pub files_total: u64,
    pub current_file: Option<String>,
    pub bytes_read: u64,
    pub bytes_total: u64,
    pub chunk_hands_raw: u64,
}

/// Optional live hooks passed by `ImportJobHandle` for real-time phase/warning/file reporting
/// across all parallel worker threads.
pub trait ImportLiveObserver: Send + Sync {
    fn on_phase(&self, phase: &str, current_file: Option<&str>);
    fn on_discovered(&self, files_total: u64, bytes_total: u64);
    fn on_file_started(&self, file_label: &str);
    fn on_file_finished(&self, files_done: u64);
    fn on_warning(&self, msg: String);
    fn on_no_hands_recognised(&self, _msg: &str) {}
    fn on_archive_entry_failed(&self, _msg: &str) {}
    fn on_entry_error(&self, _source: &str, _msg: &str) {}
    fn on_tournament_summary(&self, _summary: ParsedTournamentSummary) {}
}

/// Convert a parsed tournament summary into a persistent SQLite record.
pub fn summary_to_storage_record(s: &ParsedTournamentSummary) -> TournamentSummaryRecord {
    TournamentSummaryRecord {
        room_id: s.room as u8,
        tournament_hash: s.tournament_hash,
        tournament_id: s.tournament_id.clone(),
        title: s.title.clone(),
        format_code: s.format.map(|f| f as u8),
        buyin_cents: s.buyin_cents,
        rake_cents: s.rake_cents,
        buyin_currency: s.buyin_currency,
        players_count: s.players_count,
        total_prize_pool_cents: s.total_prize_pool_cents,
        multiplier_x100: s.multiplier_x100,
        hero_name: s.hero_name.clone(),
        hero_place: s.hero_place,
        hero_prize_cents: s.hero_prize_cents,
        started_at_ts: s.started_at_ts,
        updated_at: 0,
    }
}

/// Order-independent chunk enrichment: apply previously stored `tournament_summaries`
/// to incoming hands BEFORE segment creation.
pub fn enrich_chunk_from_summaries(
    hands: &mut [CanonicalHand],
    known: &HashMap<(u8, u64), TournamentSummaryRecord>,
) {
    if known.is_empty() {
        return;
    }
    for ch in hands {
        let Some(tid) = ch.tournament_id.as_deref() else {
            continue;
        };
        let room = Room::from_u8(ch.hand_rec.room_id);
        let th = compute_tournament_hash(room, tid);
        if th == 0 {
            continue;
        }
        let Some(sum) = known.get(&(ch.hand_rec.room_id, th)) else {
            continue;
        };
        if ch.hand_rec.format == GameFormat::Mtt as u8 {
            if let Some(sf) = sum.format_code.map(GameFormat::from_u8) {
                if matches!(
                    sf,
                    GameFormat::Pko
                        | GameFormat::MysteryBounty
                        | GameFormat::Satellite
                        | GameFormat::Sng
                        | GameFormat::BlastSpin
                        | GameFormat::Flipout
                        | GameFormat::RocketDash
                ) || (sf == GameFormat::BattleRoyale && ch.hand_rec.room_id == Room::GGPoker as u8)
                {
                    ch.hand_rec.format = sf as u8;
                    if matches!(
                        sf,
                        GameFormat::Pko | GameFormat::MysteryBounty | GameFormat::BattleRoyale
                    ) {
                        ch.hand_rec.flags |= hand_flags::HAS_PKO;
                    }
                }
            }
        }
        if let Some(sbi) = sum.buyin_cents {
            if sbi > 0 {
                ch.hand_rec.buyin_cents = sbi as i32;
                if sum.buyin_currency != 0 {
                    ch.hand_rec.buyin_currency = sum.buyin_currency;
                }
                ch.hand_rec.flags |= hand_flags::BUYIN_KNOWN;
            }
        }
    }
}

/// Persist collected tournament summaries into `meta.sqlite` and patch any matching
/// segments (handling HH-before-summary or mixed nested archives in one pass).
pub fn finalize_import_summaries(
    db: &mut pd_storage::Database,
    collected: Vec<ParsedTournamentSummary>,
) -> pd_storage::Result<(usize, usize)> {
    if collected.is_empty() {
        return Ok((0, 0));
    }
    let mut records: Vec<TournamentSummaryRecord> = Vec::with_capacity(collected.len());
    for s in &collected {
        if s.tournament_hash != 0 {
            records.push(summary_to_storage_record(s));
        }
    }
    if records.is_empty() {
        return Ok((0, 0));
    }
    let saved = db.upsert_tournament_summaries(&records)?;
    let stored = db.list_tournament_summaries()?;
    let updated_hands = if stored.is_empty() {
        db.apply_tournament_summaries_to_segments(&records)?
    } else {
        db.apply_tournament_summaries_to_segments(&stored)?
    };
    Ok((saved, updated_hands))
}

/// Thread-safe [`ImportLiveObserver`] adapter that collects [`ParsedTournamentSummary`] items
/// emitted across parallel worker threads while delegating all lifecycle callbacks to `inner`.
pub struct SummaryCollector<'a> {
    pub inner: &'a dyn ImportLiveObserver,
    summaries: Mutex<Vec<ParsedTournamentSummary>>,
}

impl<'a> SummaryCollector<'a> {
    pub fn new(inner: &'a dyn ImportLiveObserver) -> Self {
        Self {
            inner,
            summaries: Mutex::new(Vec::new()),
        }
    }

    pub fn take_summaries(&self) -> Vec<ParsedTournamentSummary> {
        self.summaries
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

impl ImportLiveObserver for SummaryCollector<'_> {
    fn on_phase(&self, phase: &str, current_file: Option<&str>) {
        self.inner.on_phase(phase, current_file);
    }
    fn on_discovered(&self, files_total: u64, bytes_total: u64) {
        self.inner.on_discovered(files_total, bytes_total);
    }
    fn on_file_started(&self, file_label: &str) {
        self.inner.on_file_started(file_label);
    }
    fn on_file_finished(&self, files_done: u64) {
        self.inner.on_file_finished(files_done);
    }
    fn on_warning(&self, msg: String) {
        self.inner.on_warning(msg);
    }
    fn on_no_hands_recognised(&self, msg: &str) {
        self.inner.on_no_hands_recognised(msg);
    }
    fn on_archive_entry_failed(&self, msg: &str) {
        self.inner.on_archive_entry_failed(msg);
    }
    fn on_entry_error(&self, source: &str, msg: &str) {
        self.inner.on_entry_error(source, msg);
    }
    fn on_tournament_summary(&self, summary: ParsedTournamentSummary) {
        if let Ok(mut g) = self.summaries.lock() {
            g.push(summary);
        }
        self.inner.on_tournament_summary(ParsedTournamentSummary {
            room: Room::Unknown,
            tournament_id: String::new(),
            tournament_hash: 0,
            title: String::new(),
            format: None,
            buyin_cents: None,
            rake_cents: None,
            buyin_currency: 0,
            players_count: None,
            total_prize_pool_cents: None,
            multiplier_x100: None,
            hero_name: String::new(),
            hero_place: None,
            hero_prize_cents: None,
            started_at_ts: None,
        });
    }
}

struct TrackingObserver<'a> {
    inner: &'a dyn ImportLiveObserver,
    saw_summary: AtomicBool,
}

impl ImportLiveObserver for TrackingObserver<'_> {
    fn on_phase(&self, phase: &str, current_file: Option<&str>) {
        self.inner.on_phase(phase, current_file);
    }
    fn on_discovered(&self, files_total: u64, bytes_total: u64) {
        self.inner.on_discovered(files_total, bytes_total);
    }
    fn on_file_started(&self, file_label: &str) {
        self.inner.on_file_started(file_label);
    }
    fn on_file_finished(&self, files_done: u64) {
        self.inner.on_file_finished(files_done);
    }
    fn on_warning(&self, msg: String) {
        self.inner.on_warning(msg);
    }
    fn on_no_hands_recognised(&self, msg: &str) {
        self.inner.on_no_hands_recognised(msg);
    }
    fn on_archive_entry_failed(&self, msg: &str) {
        self.inner.on_archive_entry_failed(msg);
    }
    fn on_entry_error(&self, source: &str, msg: &str) {
        self.inner.on_entry_error(source, msg);
    }
    fn on_tournament_summary(&self, summary: ParsedTournamentSummary) {
        self.saw_summary.store(true, Ordering::Relaxed);
        self.inner.on_tournament_summary(summary);
    }
}

fn format_archive_entry_display(file_path: &Path, archive_ctx: Option<(&str, &Path)>) -> String {
    if let Some((parent_label, root_dir)) = archive_ctx {
        if let Ok(rel) = file_path.strip_prefix(root_dir) {
            let rel_clean = rel.to_string_lossy().replace('\\', "/");
            if !rel_clean.is_empty() {
                return format!("{parent_label}::{rel_clean}");
            }
        }
        if let Some(fname) = file_path.file_name().and_then(|n| n.to_str()) {
            return format!("{parent_label}::{fname}");
        }
        return parent_label.to_string();
    }
    strip_windows_unc_prefix_str(&file_path.display().to_string())
}

fn report_archive_entry_err(
    observer: &dyn ImportLiveObserver,
    source_label: &str,
    entry_name: &str,
    msg_prefix: &str,
    e: &io::Error,
) -> (String, String) {
    let source = format!("{source_label}::{entry_name}");
    let msg = format!("{msg_prefix} {entry_name}: {e}");
    observer.on_warning(msg.clone());
    observer.on_entry_error(&source, &msg);
    (source, msg)
}

struct NoopObserver;
impl ImportLiveObserver for NoopObserver {
    fn on_phase(&self, _phase: &str, _current_file: Option<&str>) {}
    fn on_discovered(&self, _files_total: u64, _bytes_total: u64) {}
    fn on_file_started(&self, _file_label: &str) {}
    fn on_file_finished(&self, _files_done: u64) {}
    fn on_warning(&self, _msg: String) {}
}

/// One line per player whose cards were added to stored hands while the seat kept its hidden GG
/// id. Without it "duplicates 2, cards merged 2" reads as a complete merge. All ids are listed, in
/// the form that the alias editor takes.
pub fn hidden_seat_warnings(hidden_seats: &BTreeMap<String, HiddenSeats>) -> Vec<String> {
    hidden_seats
        .iter()
        .map(|(player, seats)| {
            let ids: Vec<&str> = seats.ids.iter().map(String::as_str).collect();
            format!(
                "Ник «{player}» не подставлен в уже сохранённые раздачи: карты дописаны (раздач: {}), но место в них осталось под скрытым номером GG, и в статистику «{player}» они не входят. Чтобы их учесть, импортируйте эти файлы в отдельную базу или добавьте в алиас игрока номера (рум GGPoker): {}",
                seats.hands,
                ids.join(", "),
            )
        })
        .collect()
}

/// Result of a chunk flush callback supplied by the caller (`pd-server` or `pd-cli`).
#[derive(Clone, Debug, Default)]
pub struct ChunkFlushStats {
    pub hands_parsed: u64,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    pub cards_merged: u64,
    pub hands_quarantined: u64,
    pub db_size_bytes: u64,
}

type WorkerBatch = (
    Vec<CanonicalHand>,
    Vec<(String, String, QuarantineReason)>,
);

struct WorkerBatchSink<'a> {
    tx: &'a std::sync::mpsc::SyncSender<WorkerBatch>,
    observer: &'a dyn ImportLiveObserver,
    store_raw_text: bool,
    live_hands: Option<&'a Arc<AtomicU64>>,
    fast_deduped: Option<&'a Arc<AtomicU64>>,
    fast_deduped_rooms: Option<&'a Arc<Mutex<BTreeSet<String>>>>,
    dedup: Option<&'a DedupReadHandle>,
    cancel: &'a Arc<AtomicBool>,
    rename_gg_hero: bool,
    local_ok: Vec<CanonicalHand>,
    local_q: Vec<(String, String, QuarantineReason)>,
    local_live_pending: u64,
    local_fd_pending: u64,
    local_fd_rooms: BTreeSet<&'static str>,
    stopped: bool,
}

impl<'a> WorkerBatchSink<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        tx: &'a std::sync::mpsc::SyncSender<WorkerBatch>,
        observer: &'a dyn ImportLiveObserver,
        store_raw_text: bool,
        live_hands: Option<&'a Arc<AtomicU64>>,
        fast_deduped: Option<&'a Arc<AtomicU64>>,
        fast_deduped_rooms: Option<&'a Arc<Mutex<BTreeSet<String>>>>,
        dedup: Option<&'a DedupReadHandle>,
        cancel: &'a Arc<AtomicBool>,
        rename_gg_hero: bool,
    ) -> Self {
        Self {
            tx,
            observer,
            store_raw_text,
            live_hands,
            fast_deduped,
            fast_deduped_rooms,
            dedup,
            cancel,
            rename_gg_hero,
            local_ok: Vec::with_capacity(WORKER_LOCAL_BATCH_HANDS),
            local_q: Vec::new(),
            local_live_pending: 0,
            local_fd_pending: 0,
            local_fd_rooms: BTreeSet::new(),
            stopped: false,
        }
    }

    #[inline]
    fn push_raw_hand_with_hint(&mut self, raw: &str, source_hint: pd_parsers::SourceFormatHint) {
        if self.stopped || self.cancel.load(Ordering::Relaxed) {
            self.stopped = true;
            return;
        }
        match process_one_raw_hand_with_dedup_and_obs(
            raw,
            self.store_raw_text,
            self.dedup,
            source_hint,
            Some(self.observer),
            self.rename_gg_hero,
        ) {
            WorkerHandOutcome::Canonical(ch) => {
                self.local_ok.push(ch);
                self.local_live_pending += 1;
            }
            WorkerHandOutcome::FastDeduped(room) => {
                self.local_fd_pending += 1;
                self.local_fd_rooms.insert(room);
                self.local_live_pending += 1;
            }
            WorkerHandOutcome::Quarantined(q) => self.local_q.push(q),
        }
        if self.local_live_pending >= 128 {
            if let Some(c) = self.live_hands {
                c.fetch_add(self.local_live_pending, Ordering::Relaxed);
            }
            self.local_live_pending = 0;
            if self.local_fd_pending > 0 {
                if let Some(fc) = self.fast_deduped {
                    fc.fetch_add(self.local_fd_pending, Ordering::Relaxed);
                }
                self.local_fd_pending = 0;
            }
        }
        if self.local_ok.len() + self.local_q.len() >= WORKER_LOCAL_BATCH_HANDS {
            self.flush();
        }
    }

    fn push_quarantine(&mut self, room_hint: String, snippet: String, reason: QuarantineReason) {
        if self.stopped {
            return;
        }
        self.local_q.push((room_hint, snippet, reason));
        if self.local_ok.len() + self.local_q.len() >= WORKER_LOCAL_BATCH_HANDS {
            self.flush();
        }
    }

    fn flush_counters(&mut self) {
        if self.local_live_pending > 0 {
            if let Some(c) = self.live_hands {
                c.fetch_add(self.local_live_pending, Ordering::Relaxed);
            }
            self.local_live_pending = 0;
        }
        if self.local_fd_pending > 0 {
            if let Some(fc) = self.fast_deduped {
                fc.fetch_add(self.local_fd_pending, Ordering::Relaxed);
            }
            self.local_fd_pending = 0;
        }
        if !self.local_fd_rooms.is_empty() {
            if let Some(rm) = self.fast_deduped_rooms {
                if let Ok(mut g) = rm.lock() {
                    for r in self.local_fd_rooms.iter() {
                        g.insert((*r).to_string());
                    }
                }
            }
            self.local_fd_rooms.clear();
        }
    }

    fn flush(&mut self) {
        self.flush_counters();
        if self.local_ok.is_empty() && self.local_q.is_empty() {
            return;
        }
        let ok = std::mem::replace(&mut self.local_ok, Vec::with_capacity(WORKER_LOCAL_BATCH_HANDS));
        let q = std::mem::take(&mut self.local_q);
        if self.tx.send((ok, q)).is_err() {
            self.stopped = true;
        }
    }
}

impl Drop for WorkerBatchSink<'_> {
    fn drop(&mut self) {
        if !self.cancel.load(Ordering::Relaxed) && !self.stopped {
            self.flush();
        } else {
            self.flush_counters();
        }
    }
}

/// Process a single plain/zip/7z/gz file inside a worker thread, updating `bytes_read_counter`
/// accurately by at most `credit_bytes` (so parent `.rar` files can credit proportional
/// archive bytes as extracted inner files are processed).
#[allow(clippy::too_many_arguments)]
fn process_non_external_file_in_worker(
    file_path: &Path,
    display_label: &str,
    file_size: u64,
    credit_bytes: u64,
    read_buf: &mut Vec<u8>,
    extract_base_dir: Option<&Path>,
    active_7z_decoders: Option<&AtomicUsize>,
    bytes_read_counter: &Arc<AtomicU64>,
    cancel: &Arc<AtomicBool>,
    observer: &dyn ImportLiveObserver,
    sink: &mut WorkerBatchSink<'_>,
) -> io::Result<(usize, bool, bool)> {
    if cancel.load(Ordering::Relaxed) || sink.stopped {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
    }

    let lower = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let file_name = file_path.to_string_lossy();
    let file_hint = pd_parsers::detect_source_format_hint(&file_name);
    let file_counted = Arc::new(AtomicU64::new(0));
    let mut entry_errors: Vec<(String, String)> = Vec::new();
    let mut saw_summary_file = false;
    let res: io::Result<usize> = if lower.ends_with(".zip") {
        let f = open_sequential_fast(file_path)?;
        let reader = CountingCancelReader::new(
            f,
            bytes_read_counter.clone(),
            cancel.clone(),
            file_counted.clone(),
            credit_bytes,
        );
        stream_hands_and_summaries_from_zip_reader_in_dir(
            BufReader::with_capacity(256 * 1024, reader),
            file_path,
            None,
            0,
            extract_base_dir,
            Some(cancel.as_ref()),
            &mut |src, h| {
                sink.push_raw_hand_with_hint(
                    &h,
                    pd_parsers::detect_source_ref_format_hint(&src).or(file_hint),
                )
            },
            &mut |s| {
                saw_summary_file = true;
                observer.on_tournament_summary(s);
            },
            &mut |entry_name, e| {
                let (_, msg) = report_archive_entry_err(
                    observer,
                    display_label,
                    entry_name,
                    "Ошибка в записи архива",
                    e,
                );
                entry_errors.push((entry_name.to_string(), msg));
            },
        )
    } else if is_7z_archive_name(&lower) {
        let _slot = match active_7z_decoders {
            Some(ctr) => match acquire_bounded_slot(ctr, MAX_CONCURRENT_7Z_DECODERS, cancel) {
                Some(g) => Some(g),
                None => return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled")),
            },
            None => None,
        };
        let f = open_sequential_fast(file_path)?;
        let reader = CountingCancelReader::new(
            f,
            bytes_read_counter.clone(),
            cancel.clone(),
            file_counted.clone(),
            credit_bytes,
        );
        stream_hands_and_summaries_from_7z_reader_with_cancel(
            BufReader::with_capacity(256 * 1024, reader),
            file_path,
            None,
            0,
            extract_base_dir,
            Some(cancel.as_ref()),
            &mut |src, h| {
                sink.push_raw_hand_with_hint(
                    &h,
                    pd_parsers::detect_source_ref_format_hint(&src).or(file_hint),
                )
            },
            &mut |s| {
                saw_summary_file = true;
                observer.on_tournament_summary(s);
            },
            &mut |entry_name, e| {
                let (_, msg) = report_archive_entry_err(
                    observer,
                    display_label,
                    entry_name,
                    "Ошибка в записи 7z-архива",
                    e,
                );
                entry_errors.push((entry_name.to_string(), msg));
            },
        )
    } else if lower.ends_with(".gz") {
        let f = open_sequential_fast(file_path)?;
        let reader = CountingCancelReader::new(
            f,
            bytes_read_counter.clone(),
            cancel.clone(),
            file_counted.clone(),
            credit_bytes,
        );
        let gz = MultiGzDecoder::new(BufReader::with_capacity(256 * 1024, reader));
        if lower.ends_with(".zip.gz") {
            stream_hands_and_summaries_from_zip_gz_reader_in_dir(
                gz,
                file_path,
                None,
                0,
                extract_base_dir,
                Some(cancel.as_ref()),
                &mut |src, h| {
                    sink.push_raw_hand_with_hint(
                        &h,
                        pd_parsers::detect_source_ref_format_hint(&src).or(file_hint),
                    )
                },
                &mut |s| {
                    saw_summary_file = true;
                    observer.on_tournament_summary(s);
                },
                &mut |entry_name, e| {
                    let (_, msg) = report_archive_entry_err(
                        observer,
                        display_label,
                        entry_name,
                        "Ошибка в записи архива",
                        e,
                    );
                    entry_errors.push((entry_name.to_string(), msg));
                },
            )
        } else {
            split_hands_and_summaries_stream(
                gz,
                |h| sink.push_raw_hand_with_hint(&h, file_hint),
                |s| {
                    saw_summary_file = true;
                    observer.on_tournament_summary(s.with_buyin_from_file_name(&file_name));
                },
            )
        }
    } else if file_size <= SMALL_TEXT_FILE_BYTES {
        let mut f = open_sequential_fast(file_path)?;
        read_buf.clear();
        f.read_to_end(read_buf)?;
        if credit_bytes > 0 && !cancel.load(Ordering::Relaxed) {
            bytes_read_counter.fetch_add(credit_bytes, Ordering::Relaxed);
            file_counted.store(credit_bytes, Ordering::Relaxed);
        }
        let r = split_hands_and_summaries_stream(
            Cursor::new(read_buf.as_slice()),
            |h| sink.push_raw_hand_with_hint(&h, file_hint),
            |s| {
                saw_summary_file = true;
                observer.on_tournament_summary(s.with_buyin_from_file_name(&file_name));
            },
        );
        if read_buf.capacity() > MAX_RETAINED_READ_BUF_BYTES {
            read_buf.clear();
            read_buf.shrink_to(MAX_RETAINED_READ_BUF_BYTES);
        }
        r
    } else {
        let f = open_sequential_fast(file_path)?;
        let reader = CountingCancelReader::new(
            f,
            bytes_read_counter.clone(),
            cancel.clone(),
            file_counted.clone(),
            credit_bytes,
        );
        split_hands_and_summaries_stream(
            BufReader::with_capacity(1024 * 1024, reader),
            |h| sink.push_raw_hand_with_hint(&h, file_hint),
            |s| {
                saw_summary_file = true;
                observer.on_tournament_summary(s.with_buyin_from_file_name(&file_name));
            },
        )
    };

    let had_entry_errors = !entry_errors.is_empty();
    for (entry_name, msg) in entry_errors {
        sink.push_quarantine(
            "archive".to_string(),
            format!("{display_label}::{entry_name}"),
            QuarantineReason::ParseError(msg),
        );
    }

    // Only credit remaining bytes on successful non-cancelled completion!
    if res.is_ok() && !cancel.load(Ordering::Relaxed) {
        let counted = file_counted.load(Ordering::Relaxed);
        if counted < credit_bytes {
            bytes_read_counter.fetch_add(credit_bytes - counted, Ordering::Relaxed);
        }
    }

    res.map(|raw_hands| (raw_hands, saw_summary_file, had_entry_errors))
}

/// Process a single large non-RAR file (e.g. an 8 GB `.txt`, 2 GB `.zip`, or solid `.7z`) by
/// streaming raw hands on one fast sequential reader thread and fanning out `parse+dedup+EV+enrich`
/// across `threads` workers (zero temporary disk writes for `.7z` and `.zip`!).
#[allow(clippy::too_many_arguments)]
fn process_single_large_file_parallel(
    file_path: &Path,
    file_size: u64,
    store_raw_text: bool,
    threads: usize,
    extract_base_dir: Option<&Path>,
    bytes_read_counter: &Arc<AtomicU64>,
    live_hands_counter: Option<&Arc<AtomicU64>>,
    fast_deduped_counter: Option<&Arc<AtomicU64>>,
    fast_deduped_rooms: &Arc<Mutex<BTreeSet<String>>>,
    dedup: Option<&Arc<DedupReadHandle>>,
    cancel: &Arc<AtomicBool>,
    observer: &dyn ImportLiveObserver,
    tx: &std::sync::mpsc::SyncSender<WorkerBatch>,
    rename_gg_hero: bool,
) -> io::Result<()> {
    const STREAM_PAR_BATCH: usize = 16_384;
    let lower = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let file_name = file_path.to_string_lossy();
    let file_hint = pd_parsers::detect_source_format_hint(&file_name);
    let file_counted = Arc::new(AtomicU64::new(0));
    let mut raw_buf: Vec<String> = Vec::with_capacity(STREAM_PAR_BATCH);
    let mut raw_hints: Vec<pd_parsers::SourceFormatHint> = Vec::new();
    let mut send_stopped = false;

    let flush_raw = |buf: &mut Vec<String>, hints: &mut Vec<pd_parsers::SourceFormatHint>, stopped: &mut bool| {
        if buf.is_empty() || *stopped || cancel.load(Ordering::Relaxed) {
            buf.clear();
            hints.clear();
            return;
        }
        let batch = std::mem::replace(buf, Vec::with_capacity(STREAM_PAR_BATCH));
        let hints_taken = std::mem::take(hints);
        let hints_slice = (!hints_taken.is_empty()).then_some(hints_taken.as_slice());
        let (ok, q, _fd, rooms) = process_hand_chunk_full(
            batch,
            store_raw_text,
            threads,
            live_hands_counter.cloned(),
            fast_deduped_counter.cloned(),
            dedup.cloned(),
            Some(cancel.clone()),
            hints_slice,
            file_hint,
            Some(observer),
            rename_gg_hero,
        );
        if !rooms.is_empty() {
            if let Ok(mut g) = fast_deduped_rooms.lock() {
                for r in rooms {
                    g.insert(r);
                }
            }
        }
        if (!ok.is_empty() || !q.is_empty()) && tx.send((ok, q)).is_err() {
            *stopped = true;
        }
    };

    let mut push_hand = |h: String, entry_hint: Option<pd_parsers::SourceFormatHint>| {
        if send_stopped || cancel.load(Ordering::Relaxed) {
            return;
        }
        if let Some(eh) = entry_hint {
            if raw_hints.is_empty() && !raw_buf.is_empty() {
                raw_hints.resize(raw_buf.len(), file_hint);
            }
            if !raw_hints.is_empty() || eh != file_hint {
                raw_hints.push(eh);
            }
        } else if !raw_hints.is_empty() {
            raw_hints.push(file_hint);
        }
        raw_buf.push(h);
        if raw_buf.len() >= STREAM_PAR_BATCH {
            flush_raw(&mut raw_buf, &mut raw_hints, &mut send_stopped);
        }
    };

    let res: io::Result<usize> = if lower.ends_with(".zip") {
        let f = open_sequential_fast(file_path)?;
        let reader = CountingCancelReader::new(
            f,
            bytes_read_counter.clone(),
            cancel.clone(),
            file_counted.clone(),
            file_size,
        );
        stream_hands_and_summaries_from_zip_reader_in_dir(
            BufReader::with_capacity(512 * 1024, reader),
            file_path,
            None,
            0,
            extract_base_dir,
            Some(cancel.as_ref()),
            &mut |src, h| {
                let eh = pd_parsers::detect_source_ref_format_hint(&src).or(file_hint);
                push_hand(h, Some(eh));
            },
            &mut |s| observer.on_tournament_summary(s),
            &mut |entry_name, e| {
                let clean_fp = strip_windows_unc_prefix_str(&file_path.display().to_string());
                let (source, msg) = report_archive_entry_err(
                    observer,
                    &clean_fp,
                    entry_name,
                    "Ошибка в записи архива",
                    e,
                );
                let _ = tx.send((
                    Vec::new(),
                    vec![(
                        "archive".to_string(),
                        source,
                        QuarantineReason::ParseError(msg),
                    )],
                ));
            },
        )
    } else if is_7z_archive_name(&lower) {
        let f = open_sequential_fast(file_path)?;
        let reader = CountingCancelReader::new(
            f,
            bytes_read_counter.clone(),
            cancel.clone(),
            file_counted.clone(),
            file_size,
        );
        stream_hands_and_summaries_from_7z_reader_with_cancel(
            BufReader::with_capacity(512 * 1024, reader),
            file_path,
            None,
            0,
            extract_base_dir,
            Some(cancel.as_ref()),
            &mut |src, h| {
                let eh = pd_parsers::detect_source_ref_format_hint(&src).or(file_hint);
                push_hand(h, Some(eh));
            },
            &mut |s| observer.on_tournament_summary(s),
            &mut |entry_name, e| {
                let clean_fp = strip_windows_unc_prefix_str(&file_path.display().to_string());
                let (source, msg) = report_archive_entry_err(
                    observer,
                    &clean_fp,
                    entry_name,
                    "Ошибка в записи 7z-архива",
                    e,
                );
                let _ = tx.send((
                    Vec::new(),
                    vec![(
                        "archive".to_string(),
                        source,
                        QuarantineReason::ParseError(msg),
                    )],
                ));
            },
        )
    } else if lower.ends_with(".gz") {
        let f = open_sequential_fast(file_path)?;
        let reader = CountingCancelReader::new(
            f,
            bytes_read_counter.clone(),
            cancel.clone(),
            file_counted.clone(),
            file_size,
        );
        let gz = MultiGzDecoder::new(BufReader::with_capacity(512 * 1024, reader));
        if lower.ends_with(".zip.gz") {
            stream_hands_and_summaries_from_zip_gz_reader_in_dir(
                gz,
                file_path,
                None,
                0,
                extract_base_dir,
                Some(cancel.as_ref()),
                &mut |src, h| {
                    let eh = pd_parsers::detect_source_ref_format_hint(&src).or(file_hint);
                    push_hand(h, Some(eh));
                },
                &mut |s| observer.on_tournament_summary(s),
                &mut |entry_name, e| {
                    let clean_fp = strip_windows_unc_prefix_str(&file_path.display().to_string());
                    let (source, msg) = report_archive_entry_err(
                        observer,
                        &clean_fp,
                        entry_name,
                        "Ошибка в записи архива",
                        e,
                    );
                    let _ = tx.send((
                        Vec::new(),
                        vec![(
                            "archive".to_string(),
                            source,
                            QuarantineReason::ParseError(msg),
                        )],
                    ));
                },
            )
        } else {
            split_hands_and_summaries_stream(
                gz,
                |h| push_hand(h, None),
                |s| observer.on_tournament_summary(s.with_buyin_from_file_name(&file_name)),
            )
        }
    } else {
        let f = open_sequential_fast(file_path)?;
        let reader = CountingCancelReader::new(
            f,
            bytes_read_counter.clone(),
            cancel.clone(),
            file_counted.clone(),
            file_size,
        );
        split_hands_and_summaries_stream(
            BufReader::with_capacity(1024 * 1024, reader),
            |h| push_hand(h, None),
            |s| observer.on_tournament_summary(s),
        )
    };

    flush_raw(&mut raw_buf, &mut raw_hints, &mut send_stopped);

    if res.is_ok() && !cancel.load(Ordering::Relaxed) {
        let counted = file_counted.load(Ordering::Relaxed);
        if counted < file_size {
            bytes_read_counter.fetch_add(file_size - counted, Ordering::Relaxed);
        }
    }

    res.map(|_| ())
}

/// Process an extracted `.rar` directory (recursing if it contains nested `.rar`/`.7z`
/// files!), fanning out across `sub_threads` workers when multiple inner files are present.
#[allow(clippy::too_many_arguments)]
fn process_extracted_archive_files(
    archive_label: &str,
    extract_root: &Path,
    inner_files: &[(PathBuf, u64)],
    inner_bytes_total: u64,
    archive_file_size: u64,
    store_raw_text: bool,
    sub_threads: usize,
    extract_base_dir: Option<&Path>,
    active_7z_decoders: Option<&AtomicUsize>,
    bytes_read_counter: &Arc<AtomicU64>,
    live_hands_counter: Option<&Arc<AtomicU64>>,
    fast_deduped_counter: Option<&Arc<AtomicU64>>,
    fast_deduped_rooms: &Arc<Mutex<BTreeSet<String>>>,
    dedup: Option<&Arc<DedupReadHandle>>,
    cancel: &Arc<AtomicBool>,
    tx: &std::sync::mpsc::SyncSender<WorkerBatch>,
    observer: &dyn ImportLiveObserver,
    depth: u8,
    rename_gg_hero: bool,
) -> io::Result<()> {
    if inner_files.is_empty() || depth > 4 {
        if archive_file_size > 0 && !cancel.load(Ordering::Relaxed) {
            bytes_read_counter.fetch_add(archive_file_size, Ordering::Relaxed);
        }
        return Ok(());
    }

    let credited = Arc::new(AtomicU64::new(0));
    let calc_credit = |sz: u64| -> u64 {
        if inner_bytes_total == 0 || archive_file_size == 0 {
            0
        } else {
            ((sz as u128 * archive_file_size as u128) / (inner_bytes_total as u128)) as u64
        }
    };

    let worker_n = sub_threads.clamp(1, inner_files.len());
    if worker_n <= 1 {
        let mut read_buf = Vec::with_capacity(2 * 1024 * 1024);
        let mut sink = WorkerBatchSink::new(
            tx,
            observer,
            store_raw_text,
            live_hands_counter,
            fast_deduped_counter,
            Some(fast_deduped_rooms),
            dedup.map(Arc::as_ref),
            cancel,
            rename_gg_hero,
        );
        for (p, sz) in inner_files {
            if cancel.load(Ordering::Relaxed) || sink.stopped {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "import cancelled"));
            }
            let credit = calc_credit(*sz);
            let lower = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let entry_label = format_archive_entry_display(p, Some((archive_label, extract_root)));
            if is_external_archive_name(&lower) {
                let nested_res =
                    extract_external_archive_to_dir(p, extract_base_dir, Some(cancel.as_ref()));
                if let Ok(nested) = &nested_res {
                    for name in nested.failed_entries() {
                        observer.on_entry_error(
                            &entry_label,
                            &format!("{name}: entry failed to extract (damaged archive entry)"),
                        );
                        observer.on_archive_entry_failed(&format!(
                            "Ошибка в записи архива {name}: entry failed to extract (damaged archive entry)"
                        ));
                    }
                }
                match nested_res {
                    Ok(nested) => match discover_import_files_cancellable(
                        &[nested.path().to_path_buf()],
                        Some(cancel.as_ref()),
                    ) {
                        Ok((nf, nb)) => {
                            if let Err(e) = process_extracted_archive_files(
                                &entry_label,
                                nested.path(),
                                &nf,
                                nb,
                                credit,
                                store_raw_text,
                                1,
                                extract_base_dir,
                                active_7z_decoders,
                                bytes_read_counter,
                                live_hands_counter,
                                fast_deduped_counter,
                                fast_deduped_rooms,
                                dedup,
                                cancel,
                                tx,
                                observer,
                                depth + 1,
                                rename_gg_hero,
                            ) {
                                if e.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) {
                                    return Err(e);
                                }
                                let msg = format!("Ошибка обработки вложенного архива {entry_label}: {e}");
                                observer.on_warning(msg.clone());
                                observer.on_entry_error(&entry_label, &msg);
                                sink.push_quarantine("archive".into(), entry_label.clone(), QuarantineReason::ParseError(msg));
                            }
                        }
                        Err(e) => {
                            if e.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) {
                                return Err(e);
                            }
                            let msg = format!("Ошибка обхода вложенного архива {entry_label}: {e}");
                            observer.on_warning(msg.clone());
                            observer.on_entry_error(&entry_label, &msg);
                            sink.push_quarantine("archive".into(), entry_label.clone(), QuarantineReason::ParseError(msg));
                        }
                    },
                    Err(e) => {
                        if e.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) {
                            return Err(e);
                        }
                        let msg = format!(
                            "Не удалось распаковать вложенный архив {entry_label}: {e}"
                        );
                        observer.on_warning(msg.clone());
                        observer.on_entry_error(&entry_label, &msg);
                        sink.push_quarantine("archive".into(), entry_label.clone(), QuarantineReason::ParseError(msg));
                    }
                }
            } else {
                let res = process_non_external_file_in_worker(
                    p,
                    &entry_label,
                    *sz,
                    credit,
                    &mut read_buf,
                    extract_base_dir,
                    active_7z_decoders,
                    bytes_read_counter,
                    cancel,
                    observer,
                    &mut sink,
                );
                if let Err(e) = res {
                    if e.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) {
                        return Err(e);
                    }
                    let msg = format!(
                        "Не удалось прочитать файл внутри архива {entry_label}: {e}"
                    );
                    observer.on_warning(msg.clone());
                    observer.on_entry_error(&entry_label, &msg);
                    sink.push_quarantine("archive".into(), entry_label.clone(), QuarantineReason::ParseError(msg));
                } else if let Ok((0, false, false)) = res {
                    if *sz > 0 && !cancel.load(Ordering::Relaxed) {
                        let size_kb = (*sz + 1023) / 1024;
                        let msg = format!(
                            "В непустом файле внутри архива «{entry_label}» ({size_kb} КБ) не распознано ни одной раздачи: формат не поддерживается или нет поддерживаемых раздач."
                        );
                        observer.on_warning(msg);
                    }
                }
            }
            credited.fetch_add(credit, Ordering::Relaxed);
        }
        sink.flush();
    } else {
        let next_idx = AtomicUsize::new(0);
        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(worker_n);
            for wi in 0..worker_n {
                let next_idx = &next_idx;
                let credited = &credited;
                handles.push(spawn_worker_scoped(s, &format!("pd-imp-ext{wi}"), move || -> io::Result<()> {
                    let mut read_buf = Vec::with_capacity(256 * 1024);
                    let mut sink = WorkerBatchSink::new(
                        tx,
                        observer,
                        store_raw_text,
                        live_hands_counter,
                        fast_deduped_counter,
                        Some(fast_deduped_rooms),
                        dedup.map(Arc::as_ref),
                        cancel,
                        rename_gg_hero,
                    );
                    loop {
                        if cancel.load(Ordering::Relaxed) || sink.stopped {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "import cancelled",
                            ));
                        }
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= inner_files.len() {
                            break;
                        }
                        let (ref p, sz) = inner_files[i];
                        let credit = calc_credit(sz);
                        let lower = p
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        let entry_label = format_archive_entry_display(p, Some((archive_label, extract_root)));
                        if is_external_archive_name(&lower) {
                            let nested_res = extract_external_archive_to_dir(
                                p,
                                extract_base_dir,
                                Some(cancel.as_ref()),
                            );
                            if let Ok(nested) = &nested_res {
                                for name in nested.failed_entries() {
                                    observer.on_entry_error(
                                        &entry_label,
                                        &format!("{name}: entry failed to extract (damaged archive entry)"),
                                    );
                                    observer.on_archive_entry_failed(&format!(
                                        "Ошибка в записи архива {name}: entry failed to extract (damaged archive entry)"
                                    ));
                                }
                            }
                            match nested_res {
                                Ok(nested) => match discover_import_files_cancellable(
                                    &[nested.path().to_path_buf()],
                                    Some(cancel.as_ref()),
                                ) {
                                    Ok((nf, nb)) => {
                                        if let Err(e) = process_extracted_archive_files(
                                            &entry_label,
                                            nested.path(),
                                            &nf,
                                            nb,
                                            credit,
                                            store_raw_text,
                                            1,
                                            extract_base_dir,
                                            active_7z_decoders,
                                            bytes_read_counter,
                                            live_hands_counter,
                                            fast_deduped_counter,
                                            fast_deduped_rooms,
                                            dedup,
                                            cancel,
                                            tx,
                                            observer,
                                            depth + 1,
                                            rename_gg_hero,
                                        ) {
                                            if e.kind() == io::ErrorKind::Interrupted
                                                && cancel.load(Ordering::Relaxed)
                                            {
                                                return Err(e);
                                            }
                                            let msg = format!(
                                                "Ошибка обработки вложенного архива {entry_label}: {e}"
                                            );
                                            observer.on_warning(msg.clone());
                                            observer.on_entry_error(&entry_label, &msg);
                                            sink.push_quarantine(
                                                "archive".into(),
                                                entry_label.clone(),
                                                QuarantineReason::ParseError(msg),
                                            );
                                        }
                                    }
                                    Err(e) => {
                                        if e.kind() == io::ErrorKind::Interrupted
                                            && cancel.load(Ordering::Relaxed)
                                        {
                                            return Err(e);
                                        }
                                        let msg = format!(
                                            "Ошибка обхода вложенного архива {entry_label}: {e}"
                                        );
                                        observer.on_warning(msg.clone());
                                        observer.on_entry_error(&entry_label, &msg);
                                        sink.push_quarantine(
                                            "archive".into(),
                                            entry_label.clone(),
                                            QuarantineReason::ParseError(msg),
                                        );
                                    }
                                },
                                Err(e) => {
                                    if e.kind() == io::ErrorKind::Interrupted
                                        && cancel.load(Ordering::Relaxed)
                                    {
                                        return Err(e);
                                    }
                                    let msg = format!(
                                        "Не удалось распаковать вложенный архив {entry_label}: {e}"
                                    );
                                    observer.on_warning(msg.clone());
                                    observer.on_entry_error(&entry_label, &msg);
                                    sink.push_quarantine(
                                        "archive".into(),
                                        entry_label.clone(),
                                        QuarantineReason::ParseError(msg),
                                    );
                                }
                            }
                        } else {
                            let res = process_non_external_file_in_worker(
                                p,
                                &entry_label,
                                sz,
                                credit,
                                &mut read_buf,
                                extract_base_dir,
                                active_7z_decoders,
                                bytes_read_counter,
                                cancel,
                                observer,
                                &mut sink,
                            );
                            if let Err(e) = res {
                                if e.kind() == io::ErrorKind::Interrupted
                                    && cancel.load(Ordering::Relaxed)
                                {
                                    return Err(e);
                                }
                                let msg = format!(
                                    "Не удалось прочитать файл внутри архива {entry_label}: {e}"
                                );
                                observer.on_warning(msg.clone());
                                observer.on_entry_error(&entry_label, &msg);
                                sink.push_quarantine(
                                    "archive".into(),
                                    entry_label.clone(),
                                    QuarantineReason::ParseError(msg),
                                );
                            } else if let Ok((0, false, false)) = res {
                                if sz > 0 && !cancel.load(Ordering::Relaxed) {
                                    let size_kb = (sz + 1023) / 1024;
                                    let msg = format!(
                                        "В непустом файле внутри архива «{entry_label}» ({size_kb} КБ) не распознано ни одной раздачи: формат не поддерживается или нет поддерживаемых раздач."
                                    );
                                    observer.on_warning(msg);
                                }
                            }
                        }
                        credited.fetch_add(credit, Ordering::Relaxed);
                    }
                    sink.flush();
                    Ok(())
                }));
            }
            for h in handles {
                let _ = h.join();
            }
        });
    }

    if !cancel.load(Ordering::Relaxed) {
        let c = credited.load(Ordering::Relaxed);
        if c < archive_file_size {
            bytes_read_counter.fetch_add(archive_file_size - c, Ordering::Relaxed);
        }
    }
    Ok(())
}

/// Streams all files in `paths`, batches raw hands into [`IMPORT_CHUNK_HANDS`] (50,000)-hand chunks,
/// processes files and hands in parallel (with All-in EV ALWAYS ON and full `.rar`/`.7z`/`.zip`/`.gz`
/// support), and invokes `on_chunk` to flush each chunk to `.pddb`.
/// Returns `Ok(cancelled)` (`true` if stopped cooperatively via `cancel`).
pub fn stream_process_paths<FChunk, FFile>(
    paths: &[PathBuf],
    store_raw_text: bool,
    threads: usize,
    cancel: Arc<AtomicBool>,
    bytes_read_counter: Arc<AtomicU64>,
    on_file_progress: FFile,
    on_chunk: FChunk,
) -> anyhow::Result<bool>
where
    FFile: FnMut(&StreamProgress),
    FChunk: FnMut(
        Vec<CanonicalHand>,
        Vec<(String, String, QuarantineReason)>,
        &StreamProgress,
    ) -> anyhow::Result<()>,
{
    stream_process_paths_with_live_counter(
        paths,
        store_raw_text,
        threads,
        cancel,
        bytes_read_counter,
        None,
        on_file_progress,
        on_chunk,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn stream_process_paths_with_live_counter<FChunk, FFile>(
    paths: &[PathBuf],
    store_raw_text: bool,
    threads: usize,
    cancel: Arc<AtomicBool>,
    bytes_read_counter: Arc<AtomicU64>,
    live_hands_counter: Option<Arc<AtomicU64>>,
    on_file_progress: FFile,
    on_chunk: FChunk,
) -> anyhow::Result<bool>
where
    FFile: FnMut(&StreamProgress),
    FChunk: FnMut(
        Vec<CanonicalHand>,
        Vec<(String, String, QuarantineReason)>,
        &StreamProgress,
    ) -> anyhow::Result<()>,
{
    let noop = NoopObserver;
    stream_process_paths_with_observer(
        paths,
        store_raw_text,
        threads,
        cancel,
        bytes_read_counter,
        live_hands_counter,
        &noop,
        on_file_progress,
        on_chunk,
    )
}

/// Full-featured parallel streaming importer with live phase/warning observer hooks.
#[allow(clippy::too_many_arguments)]
pub fn stream_process_paths_with_observer<FChunk, FFile>(
    paths: &[PathBuf],
    store_raw_text: bool,
    threads: usize,
    cancel: Arc<AtomicBool>,
    bytes_read_counter: Arc<AtomicU64>,
    live_hands_counter: Option<Arc<AtomicU64>>,
    observer: &dyn ImportLiveObserver,
    on_file_progress: FFile,
    on_chunk: FChunk,
) -> anyhow::Result<bool>
where
    FFile: FnMut(&StreamProgress),
    FChunk: FnMut(
        Vec<CanonicalHand>,
        Vec<(String, String, QuarantineReason)>,
        &StreamProgress,
    ) -> anyhow::Result<()>,
{
    let (cancelled, _, _) = stream_process_paths_with_dedup(
        paths,
        store_raw_text,
        threads,
        cancel,
        bytes_read_counter,
        live_hands_counter,
        None,
        None,
        observer,
        on_file_progress,
        on_chunk,
    )?;
    Ok(cancelled)
}

/// Full-featured parallel streaming importer with worker-side lock-free duplicate prefiltering.
/// Returns `(cancelled, fast_deduped_count, fast_deduped_rooms)`.
#[allow(clippy::too_many_arguments)]
pub fn stream_process_paths_with_dedup<FChunk, FFile>(
    paths: &[PathBuf],
    store_raw_text: bool,
    threads: usize,
    cancel: Arc<AtomicBool>,
    bytes_read_counter: Arc<AtomicU64>,
    live_hands_counter: Option<Arc<AtomicU64>>,
    fast_deduped_counter: Option<Arc<AtomicU64>>,
    dedup: Option<Arc<DedupReadHandle>>,
    observer: &dyn ImportLiveObserver,
    on_file_progress: FFile,
    on_chunk: FChunk,
) -> anyhow::Result<(bool, u64, Vec<String>)>
where
    FFile: FnMut(&StreamProgress),
    FChunk: FnMut(
        Vec<CanonicalHand>,
        Vec<(String, String, QuarantineReason)>,
        &StreamProgress,
    ) -> anyhow::Result<()>,
{
    stream_process_paths_with_dedup_in_dir(
        paths,
        store_raw_text,
        threads,
        None,
        cancel,
        bytes_read_counter,
        live_hands_counter,
        fast_deduped_counter,
        dedup,
        observer,
        on_file_progress,
        on_chunk,
    )
}

/// Full-featured parallel streaming importer placing any transient `.rar` extraction strictly
/// inside `extract_base_dir` (typically `<db_path>/.import_tmp` on the database's own drive,
/// never filling `%LOCALAPPDATA%\Temp`), while `.7z` and `.zip` stream in memory.
#[allow(clippy::too_many_arguments)]
pub fn stream_process_paths_with_dedup_in_dir<FChunk, FFile>(
    paths: &[PathBuf],
    store_raw_text: bool,
    threads: usize,
    extract_base_dir: Option<&Path>,
    cancel: Arc<AtomicBool>,
    bytes_read_counter: Arc<AtomicU64>,
    live_hands_counter: Option<Arc<AtomicU64>>,
    fast_deduped_counter: Option<Arc<AtomicU64>>,
    dedup: Option<Arc<DedupReadHandle>>,
    observer: &dyn ImportLiveObserver,
    on_file_progress: FFile,
    on_chunk: FChunk,
) -> anyhow::Result<(bool, u64, Vec<String>)>
where
    FFile: FnMut(&StreamProgress),
    FChunk: FnMut(
        Vec<CanonicalHand>,
        Vec<(String, String, QuarantineReason)>,
        &StreamProgress,
    ) -> anyhow::Result<()>,
{
    stream_process_paths_with_dedup_and_rename_in_dir(
        paths,
        store_raw_text,
        threads,
        extract_base_dir,
        cancel,
        bytes_read_counter,
        live_hands_counter,
        fast_deduped_counter,
        dedup,
        observer,
        false,
        on_file_progress,
        on_chunk,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn stream_process_paths_with_dedup_and_rename_in_dir<FChunk, FFile>(
    paths: &[PathBuf],
    store_raw_text: bool,
    threads: usize,
    extract_base_dir: Option<&Path>,
    cancel: Arc<AtomicBool>,
    bytes_read_counter: Arc<AtomicU64>,
    live_hands_counter: Option<Arc<AtomicU64>>,
    fast_deduped_counter: Option<Arc<AtomicU64>>,
    dedup: Option<Arc<DedupReadHandle>>,
    observer: &dyn ImportLiveObserver,
    rename_gg_hero: bool,
    mut on_file_progress: FFile,
    mut on_chunk: FChunk,
) -> anyhow::Result<(bool, u64, Vec<String>)>
where
    FFile: FnMut(&StreamProgress),
    FChunk: FnMut(
        Vec<CanonicalHand>,
        Vec<(String, String, QuarantineReason)>,
        &StreamProgress,
    ) -> anyhow::Result<()>,
{
    let tracked_obs = TrackingObserver {
        inner: observer,
        saw_summary: AtomicBool::new(false),
    };
    let observer: &dyn ImportLiveObserver = &tracked_obs;
    observer.on_phase("scanning", None);
    let (mut files, bytes_total) = match discover_import_files_cancellable(paths, Some(cancel.as_ref())) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) => {
            return Ok((true, 0, Vec::new()));
        }
        Err(e) => return Err(e.into()),
    };
    // Longest-Processing-Time-First (LPT) ONLY when there are few large files (<= 64).
    // On thousands of files (e.g. 63k files on exFAT/USB), global size sorting destroys
    // directory locality, scatters duplicates across segments, and explodes SQLite player churn.
    if files.len() > 1 && files.len() <= 64 {
        files.sort_unstable_by(|a, b| b.1.cmp(&a.1));
    }
    let files_total = files.len() as u64;
    observer.on_discovered(files_total, bytes_total);

    let mut progress = StreamProgress {
        files_done: 0,
        files_total,
        current_file: None,
        bytes_read: 0,
        bytes_total,
        chunk_hands_raw: 0,
    };
    on_file_progress(&progress);

    if files.is_empty() {
        return Ok((false, 0, Vec::new()));
    }

    let worker_count = threads.clamp(1, max_import_threads());
    let files_done_atomic = Arc::new(AtomicU64::new(0));
    let next_file_idx = Arc::new(AtomicUsize::new(0));
    let active_extractions = Arc::new(AtomicUsize::new(0));
    let active_7z_decoders = Arc::new(AtomicUsize::new(0));
    let fatal_err: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
    let unrecognized_files: Arc<Mutex<Vec<(String, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let fd_counter = fast_deduped_counter.unwrap_or_else(|| Arc::new(AtomicU64::new(0)));
    let fd_rooms: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));

    // Bounded channel of 512-hand mini-batches (16 slots = ~8k hands max in flight -> prevents worker stalls at low RAM).
    let (tx, rx) = std::sync::mpsc::sync_channel::<WorkerBatch>(16);

    let single_name = files[0]
        .0
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let single_large_non_external = files.len() == 1
        && !is_external_archive_name(single_name)
        && (files[0].1 >= 4 * 1024 * 1024
            || (is_7z_archive_name(single_name) && files[0].1 >= 256 * 1024));
    // Also fan out across all `worker_count` threads when there are fewer huge non-external files
    // than worker threads (e.g., 2..11 files of 50-300 MB each), avoiding idle cores & single-file tails!
    let few_huge_non_external = !single_large_non_external
        && files.len() < worker_count
        && files.iter().all(|(p, sz)| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !is_external_archive_name(name) && *sz >= 16 * 1024 * 1024
        });

    let mut chunk_err: Option<anyhow::Error> = None;
    let chunk_limit = effective_import_chunk_hands();
    let mut total_hands_emitted: u64 = 0;

    std::thread::scope(|s| {
        if single_large_non_external || few_huge_non_external {
            let files_ref = &files;
            let tx_p = tx.clone();
            let bytes_c = bytes_read_counter.clone();
            let live_c = live_hands_counter.clone();
            let fd_c = fd_counter.clone();
            let fd_r = fd_rooms.clone();
            let dedup_p = dedup.clone();
            let cancel_p = cancel.clone();
            let files_done_p = files_done_atomic.clone();
            let fatal_p = fatal_err.clone();
            spawn_worker_scoped(s, "pd-imp-single", move || {
                for (fp, fsz) in files_ref {
                    if cancel_p.load(Ordering::Relaxed) {
                        break;
                    }
                    let clean_name = strip_windows_unc_prefix_str(&fp.display().to_string());
                    observer.on_phase("importing", Some(&clean_name));
                    observer.on_file_started(&clean_name);
                    let run_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        process_single_large_file_parallel(
                            fp,
                            *fsz,
                            store_raw_text,
                            worker_count,
                            extract_base_dir,
                            &bytes_c,
                            live_c.as_ref(),
                            Some(&fd_c),
                            &fd_r,
                            dedup_p.as_ref(),
                            &cancel_p,
                            observer,
                            &tx_p,
                            rename_gg_hero,
                        )
                    }));
                    let effective = match run_res {
                        Ok(r) => r,
                        Err(payload) => Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("internal panic: {}", panic_payload_to_string(payload)),
                        )),
                    };
                    if let Err(e) = effective {
                        if !(e.kind() == io::ErrorKind::Interrupted
                            && cancel_p.load(Ordering::Relaxed))
                        {
                            if let Ok(mut g) = fatal_p.lock() {
                                if g.is_none() {
                                    *g = Some(anyhow::anyhow!(
                                        "failed reading import file {}: {e}",
                                        fp.display()
                                    ));
                                }
                            }
                            cancel_p.store(true, Ordering::Relaxed);
                        }
                        break;
                    } else {
                        let done = files_done_p.fetch_add(1, Ordering::Relaxed) + 1;
                        observer.on_file_finished(done);
                    }
                }
                drop(tx_p);
            });
        } else {
            let spawn_workers = worker_count.min(files.len()).max(1);
            observer.on_phase("importing", None);

            for wi in 0..spawn_workers {
                let files_ref = &files;
                let tx_w = tx.clone();
                let bytes_c = bytes_read_counter.clone();
                let live_c = live_hands_counter.clone();
                let fd_c = fd_counter.clone();
                let fd_r = fd_rooms.clone();
                let dedup_w = dedup.clone();
                let cancel_w = cancel.clone();
                let files_done_w = files_done_atomic.clone();
                let next_idx_w = next_file_idx.clone();
                let active_ext_w = active_extractions.clone();
                let active_7z_w = active_7z_decoders.clone();
                let fatal_w = fatal_err.clone();
                let unrec_w = unrecognized_files.clone();

                spawn_worker_scoped(s, &format!("pd-imp-w{wi}"), move || {
                    let mut read_buf = Vec::with_capacity(256 * 1024);
                    let mut sink = WorkerBatchSink::new(
                        &tx_w,
                        observer,
                        store_raw_text,
                        live_c.as_ref(),
                        Some(&fd_c),
                        Some(&fd_r),
                        dedup_w.as_deref(),
                        &cancel_w,
                        rename_gg_hero,
                    );

                    loop {
                        if cancel_w.load(Ordering::Relaxed) || sink.stopped {
                            break;
                        }
                        let idx = next_idx_w.fetch_add(1, Ordering::Relaxed);
                        if idx >= files_ref.len() {
                            break;
                        }

                        let (ref file_path, file_size) = files_ref[idx];
                        let clean_name =
                            strip_windows_unc_prefix_str(&file_path.display().to_string());
                        let lower = file_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();

                        observer.on_file_started(&clean_name);

                        if is_external_archive_name(&lower) {
                            // Bound concurrent archive extractions to avoid disk thrashing.
                            loop {
                                if cancel_w.load(Ordering::Relaxed) || sink.stopped {
                                    break;
                                }
                                let cur = active_ext_w.load(Ordering::Acquire);
                                if cur < MAX_CONCURRENT_EXTRACTIONS
                                    && active_ext_w
                                        .compare_exchange(
                                            cur,
                                            cur + 1,
                                            Ordering::AcqRel,
                                            Ordering::Relaxed,
                                        )
                                        .is_ok()
                                {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            if cancel_w.load(Ordering::Relaxed) || sink.stopped {
                                break;
                            }

                            // Show "extracting" phase when this is the sole file or no hands have arrived yet.
                            let show_extract_phase = files_ref.len() == 1
                                || live_c
                                    .as_ref()
                                    .is_some_and(|c| c.load(Ordering::Relaxed) == 0);
                            if show_extract_phase {
                                observer.on_phase("extracting", Some(&clean_name));
                            }

                            let extract_res = extract_external_archive_to_dir(
                                file_path,
                                extract_base_dir,
                                Some(cancel_w.as_ref()),
                            );
                            active_ext_w.fetch_sub(1, Ordering::Release);

                            if show_extract_phase {
                                observer.on_phase("importing", Some(&clean_name));
                            }

                            match extract_res {
                                Ok(extracted) => {
                                    for name in extracted.failed_entries() {
                                        observer.on_entry_error(
                                            &clean_name,
                                            &format!("{name}: entry failed to extract (damaged archive entry)"),
                                        );
                                        observer.on_archive_entry_failed(&format!(
                                            "Ошибка в записи архива {name}: entry failed to extract (damaged archive entry)"
                                        ));
                                    }
                                    match discover_import_files_cancellable(
                                        &[extracted.path().to_path_buf()],
                                        Some(cancel_w.as_ref()),
                                    ) {
                                        Ok((inner_files, inner_bytes)) => {
                                            if inner_files.is_empty() {
                                                observer.on_warning(format!(
                                                    "Архив {} распакован ({}), но внутри не найдено файлов с раздачами.",
                                                    file_path
                                                        .file_name()
                                                        .and_then(|n| n.to_str())
                                                        .unwrap_or(&clean_name),
                                                    extracted.backend_label()
                                                ));
                                                bytes_c.fetch_add(file_size, Ordering::Relaxed);
                                            } else {
                                                let queue_drained =
                                                    next_idx_w.load(Ordering::Relaxed) >= files_ref.len();
                                                let sub_threads = if files_ref.len() == 1 || queue_drained {
                                                    worker_count
                                                } else {
                                                    1
                                                };
                                                let arch_name = file_path
                                                    .file_name()
                                                    .and_then(|n| n.to_str())
                                                    .unwrap_or(&clean_name);
                                                if let Err(e) = process_extracted_archive_files(
                                                    arch_name,
                                                    extracted.path(),
                                                    &inner_files,
                                                    inner_bytes,
                                                    file_size,
                                                    store_raw_text,
                                                    sub_threads,
                                                    extract_base_dir,
                                                    Some(active_7z_w.as_ref()),
                                                    &bytes_c,
                                                    live_c.as_ref(),
                                                    Some(&fd_c),
                                                    &fd_r,
                                                    dedup_w.as_ref(),
                                                    &cancel_w,
                                                    &tx_w,
                                                    observer,
                                                    0,
                                                    rename_gg_hero,
                                                ) {
                                                    if e.kind() == io::ErrorKind::Interrupted
                                                        && cancel_w.load(Ordering::Relaxed)
                                                    {
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            if e.kind() == io::ErrorKind::Interrupted
                                                && cancel_w.load(Ordering::Relaxed)
                                            {
                                                break;
                                            }
                                            let msg = format!(
                                                "Ошибка чтения распакованного архива {}: {e}",
                                                file_path
                                                    .file_name()
                                                    .and_then(|n| n.to_str())
                                                    .unwrap_or(&clean_name)
                                            );
                                            observer.on_warning(msg.clone());
                                            observer.on_entry_error(&clean_name, &msg);
                                            bytes_c.fetch_add(file_size, Ordering::Relaxed);
                                        }
                                    }
                                }
                                Err(e) => {
                                    if e.kind() == io::ErrorKind::Interrupted
                                        && cancel_w.load(Ordering::Relaxed)
                                    {
                                        break;
                                    }
                                    let msg = format!(
                                        "Не удалось распаковать архив {}: {e}",
                                        file_path
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or(&clean_name)
                                    );
                                    if files_ref.len() == 1 {
                                        if let Ok(mut g) = fatal_w.lock() {
                                            if g.is_none() {
                                                *g = Some(anyhow::anyhow!("{msg}"));
                                            }
                                        }
                                        cancel_w.store(true, Ordering::Relaxed);
                                        break;
                                    }
                                    observer.on_warning(msg.clone());
                                    observer.on_entry_error(&clean_name, &msg);
                                    sink.push_quarantine(
                                        "archive".to_string(),
                                        clean_name.clone(),
                                        QuarantineReason::ParseError(msg),
                                    );
                                    bytes_c.fetch_add(file_size, Ordering::Relaxed);
                                }
                            }
                        } else {
                            let file_res =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    process_non_external_file_in_worker(
                                        file_path,
                                        &clean_name,
                                        file_size,
                                        file_size,
                                        &mut read_buf,
                                        extract_base_dir,
                                        Some(active_7z_w.as_ref()),
                                        &bytes_c,
                                        &cancel_w,
                                        observer,
                                        &mut sink,
                                    )
                                }))
                                .unwrap_or_else(|payload| {
                                    Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        format!(
                                            "internal decoder panic: {}",
                                            panic_payload_to_string(payload)
                                        ),
                                    ))
                                });
                            match file_res {
                                Ok((raw_hands, saw_summary_file, had_entry_errors)) => {
                                    if !cancel_w.load(Ordering::Relaxed)
                                        && file_size > 0
                                        && raw_hands == 0
                                        && !saw_summary_file
                                        && !had_entry_errors
                                    {
                                        if let Ok(mut g) = unrec_w.lock() {
                                            g.push((clean_name.clone(), file_size));
                                        }
                                    }
                                }
                                Err(e) => {
                                    if e.kind() == io::ErrorKind::Interrupted
                                        && cancel_w.load(Ordering::Relaxed)
                                    {
                                        break;
                                    }
                                    let msg = format!(
                                        "Не удалось прочитать файл {}: {e}",
                                        file_path
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or(&clean_name)
                                    );
                                    if files_ref.len() == 1 {
                                        if let Ok(mut g) = fatal_w.lock() {
                                            if g.is_none() {
                                                *g = Some(anyhow::anyhow!("{msg}"));
                                            }
                                        }
                                        cancel_w.store(true, Ordering::Relaxed);
                                        break;
                                    }
                                    observer.on_warning(msg.clone());
                                    observer.on_entry_error(&clean_name, &msg);
                                    sink.push_quarantine(
                                        "file".to_string(),
                                        clean_name.clone(),
                                        QuarantineReason::ParseError(msg),
                                    );
                                }
                            }
                        }

                        let done = files_done_w.fetch_add(1, Ordering::Relaxed) + 1;
                        observer.on_file_finished(done);
                    }

                    sink.flush();
                    drop(sink);
                    drop(tx_w);
                });
            }
        }

        // Drop original sender so `rx` closes cleanly as soon as all workers exit.
        drop(tx);

        // Coalesce incoming 512-hand mini-batches into adaptive 25k/50k-hand segments before invoking `on_chunk`.
        let mut acc_ok: Vec<CanonicalHand> = Vec::with_capacity(chunk_limit);
        let mut acc_q: Vec<(String, String, QuarantineReason)> = Vec::new();

        while let Ok((mut ok, mut q)) = rx.recv() {
            if chunk_err.is_some() || cancel.load(Ordering::Relaxed) {
                break;
            }
            acc_ok.append(&mut ok);
            acc_q.append(&mut q);
            if acc_ok.len() + acc_q.len() >= chunk_limit {
                let batch_ok =
                    std::mem::replace(&mut acc_ok, Vec::with_capacity(chunk_limit));
                let batch_q = std::mem::take(&mut acc_q);
                let batch_raw = (batch_ok.len() + batch_q.len()) as u64;
                total_hands_emitted += batch_raw;
                progress.files_done = files_done_atomic.load(Ordering::Relaxed);
                progress.bytes_read = bytes_read_counter.load(Ordering::Relaxed).min(bytes_total);
                progress.chunk_hands_raw = batch_raw;
                on_file_progress(&progress);
                if let Err(e) = on_chunk(batch_ok, batch_q, &progress) {
                    chunk_err = Some(e);
                    cancel.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        // Immediately drop `rx` on exit/cancel so any worker blocked on `tx.send()` wakes up instantly!
        drop(rx);

        if chunk_err.is_none()
            && !cancel.load(Ordering::Relaxed)
            && (!acc_ok.is_empty() || !acc_q.is_empty())
        {
            let batch_ok = std::mem::take(&mut acc_ok);
            let batch_q = std::mem::take(&mut acc_q);
            let batch_raw = (batch_ok.len() + batch_q.len()) as u64;
            total_hands_emitted += batch_raw;
            progress.files_done = files_done_atomic.load(Ordering::Relaxed);
            progress.bytes_read = bytes_read_counter.load(Ordering::Relaxed).min(bytes_total);
            progress.chunk_hands_raw = batch_raw;
            on_file_progress(&progress);
            if let Err(e) = on_chunk(batch_ok, batch_q, &progress) {
                chunk_err = Some(e);
                cancel.store(true, Ordering::Relaxed);
            }
        }
    });

    if let Some(err) = chunk_err {
        return Err(err);
    }
    if let Ok(mut g) = fatal_err.lock() {
        if let Some(err) = g.take() {
            return Err(err);
        }
    }

    let cancelled = cancel.load(Ordering::Relaxed);
    if !cancelled {
        progress.files_done = files_total;
        progress.bytes_read = bytes_total;
        on_file_progress(&progress);
    }
    let total_fd = fd_counter.load(Ordering::Relaxed);
    let saw_summary = tracked_obs.saw_summary.load(Ordering::Relaxed);
    let unrec_list = unrecognized_files
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    if !cancelled
        && total_hands_emitted == 0
        && total_fd == 0
        && !saw_summary
        && files_total > 0
        && bytes_total > 0
    {
        let first_name = files
            .first()
            .and_then(|(p, _)| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        let size_kb = (bytes_total + 1023) / 1024;
        let msg = format!(
            "В {files_total} непустых файлах ({size_kb} КБ, например «{first_name}») не распознано ни одной раздачи: формат истории рук не поддерживается либо файлы не содержат раздач (например, summary турнира)."
        );
        observer.on_warning(msg.clone());
        observer.on_no_hands_recognised(&msg);
    } else if !cancelled && !unrec_list.is_empty() {
        let sample_names: Vec<String> = unrec_list
            .iter()
            .take(3)
            .map(|(p, _)| {
                Path::new(p)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(p.as_str())
                    .to_string()
            })
            .collect();
        let unrec_bytes: u64 = unrec_list.iter().map(|(_, sz)| *sz).sum();
        let size_kb = (unrec_bytes + 1023) / 1024;
        let msg = format!(
            "Частичный пропуск при смешанном импорте: в {} из {} непустых файлов ({size_kb} КБ: {}) не распознано ни одной раздачи.",
            unrec_list.len(),
            files_total,
            sample_names.join(", ")
        );
        observer.on_warning(msg);
    }
    let rooms_vec = fd_rooms
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default();
    Ok((cancelled, total_fd, rooms_vec))
}

// ============================================================================
// Async Import Job Registry (`POST /api/import/start`, `GET /api/import/jobs/*`)
// ============================================================================

#[derive(Clone, Debug, Serialize)]
pub struct ImportJobStatusDto {
    pub job_id: String,
    /// `"running" | "done" | "cancelled" | "error"`
    pub status: String,
    /// `"indexing" | "scanning" | "extracting" | "importing" | "finishing" | "done"`
    pub phase: String,
    pub upload_id: Option<u32>,
    pub db_path: String,
    pub path: String,
    pub store_raw_text: bool,
    pub files_done: u64,
    pub files_total: u64,
    pub current_file: Option<String>,
    pub bytes_read: u64,
    pub bytes_total: u64,
    pub hands_parsed: u64,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    pub cards_merged: u64,
    pub hands_quarantined: u64,
    #[serde(default)]
    pub summaries_imported: usize,
    /// Overall average speed (`total_hands / elapsed_sec`).
    pub hands_per_sec: f64,
    /// Live rolling speed over the recent ~3s window (honest `0.0` on stall).
    pub instant_hands_per_sec: f64,
    pub elapsed_sec: f64,
    pub eta_sec: Option<f64>,
    pub db_size_bytes: u64,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

struct SpeedTracker {
    samples: VecDeque<(Instant, u64, u64)>, // (timestamp, total_hands, total_bytes)
    first_hand_at: Option<Instant>,
}

impl SpeedTracker {
    fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(24),
            first_hand_at: None,
        }
    }

    fn record_and_compute(
        &mut self,
        now: Instant,
        total_hands: u64,
        total_bytes: u64,
        bytes_total: u64,
    ) -> (f64, Option<f64>) {
        if total_hands > 0 && self.first_hand_at.is_none() {
            self.first_hand_at = Some(now);
        }

        let should_push = self
            .samples
            .back()
            .is_none_or(|(t, _, _)| now.duration_since(*t) >= Duration::from_millis(150));
        if should_push {
            self.samples.push_back((now, total_hands, total_bytes));
            while self.samples.len() > 24 {
                self.samples.pop_front();
            }
        }

        // Find oldest sample within the last 3.5 seconds (or the oldest available if >= 0.20s ago).
        let window_start = now
            .checked_sub(Duration::from_millis(3_500))
            .unwrap_or(now);
        let anchor = self
            .samples
            .iter()
            .find(|(t, _, _)| *t >= window_start)
            .or_else(|| self.samples.front())
            .copied();

        let instant_hps = if let Some((t0, h0, _)) = anchor {
            let dt = now.duration_since(t0).as_secs_f64();
            if dt >= 0.20 {
                if total_hands > h0 {
                    (total_hands - h0) as f64 / dt
                } else {
                    // Honest 0.0 on stall instead of faking lifetime average.
                    0.0
                }
            } else if let Some(fh) = self.first_hand_at {
                let dt_fh = now.duration_since(fh).as_secs_f64();
                if dt_fh >= 0.05 && total_hands > 0 {
                    total_hands as f64 / dt_fh
                } else {
                    0.0
                }
            } else {
                0.0
            }
        } else {
            0.0
        };

        let eta = if bytes_total > 0 && total_bytes > 0 && total_bytes < bytes_total {
            if let Some((t0, _, b0)) = anchor {
                let dt = now.duration_since(t0).as_secs_f64();
                if dt >= 0.30 && total_bytes > b0 {
                    let bps = (total_bytes - b0) as f64 / dt;
                    if bps > 0.0 {
                        Some((bytes_total - total_bytes) as f64 / bps)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        (instant_hps, eta)
    }
}

pub struct ImportJobHandle {
    pub job_id: String,
    pub seq: u64,
    pub started_at: Instant,
    pub cancel: Arc<AtomicBool>,
    pub bytes_read: Arc<AtomicU64>,
    pub live_hands: Arc<AtomicU64>,
    pub fast_deduped: Arc<AtomicU64>,
    pub files_done: Arc<AtomicU64>,
    speed_tracker: Mutex<SpeedTracker>,
    pub inner: Mutex<ImportJobStatusDto>,
}

impl ImportJobHandle {
    pub fn snapshot(&self) -> ImportJobStatusDto {
        let mut dto = self
            .inner
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| ImportJobStatusDto {
                job_id: self.job_id.clone(),
                status: "error".into(),
                phase: "error".into(),
                upload_id: None,
                db_path: String::new(),
                path: String::new(),
                store_raw_text: true,
                files_done: 0,
                files_total: 0,
                current_file: None,
                bytes_read: 0,
                bytes_total: 0,
                hands_parsed: 0,
                hands_inserted: 0,
                hands_deduped: 0,
                cards_merged: 0,
                hands_quarantined: 0,
                summaries_imported: 0,
                hands_per_sec: 0.0,
                instant_hands_per_sec: 0.0,
                elapsed_sec: 0.0,
                eta_sec: None,
                db_size_bytes: 0,
                warnings: Vec::new(),
                error: Some("job state lock poisoned".into()),
            });

        if dto.status == "running" {
            let now = Instant::now();
            let elapsed = now.duration_since(self.started_at).as_secs_f64();
            let live_bytes = self
                .bytes_read
                .load(Ordering::Relaxed)
                .min(dto.bytes_total.max(dto.bytes_read));
            let live_files = self
                .files_done
                .load(Ordering::Relaxed)
                .min(dto.files_total.max(dto.files_done));
            dto.bytes_read = live_bytes;
            dto.files_done = live_files.max(dto.files_done);
            dto.elapsed_sec = elapsed;

            let live_fd = self.fast_deduped.load(Ordering::Relaxed);
            dto.hands_deduped = dto.hands_deduped.saturating_add(live_fd);
            let flushed_parsed = dto.hands_parsed.saturating_add(live_fd);
            let live_parsed = self.live_hands.load(Ordering::Relaxed);
            dto.hands_parsed = flushed_parsed.max(live_parsed);
            let total_done = dto.hands_parsed.saturating_add(dto.hands_quarantined);
            dto.hands_per_sec = if elapsed > 0.05 {
                total_done as f64 / elapsed
            } else {
                0.0
            };

            let (instant_hps, rolling_eta) = self
                .speed_tracker
                .lock()
                .map(|mut st| st.record_and_compute(now, total_done, live_bytes, dto.bytes_total))
                .unwrap_or((dto.hands_per_sec, None));
            dto.instant_hands_per_sec = instant_hps;

            dto.eta_sec = rolling_eta.or_else(|| {
                if dto.bytes_total > 0
                    && live_bytes > 0
                    && live_bytes < dto.bytes_total
                    && elapsed >= 0.25
                {
                    let bps = (live_bytes as f64) / elapsed;
                    if bps > 0.0 {
                        Some(((dto.bytes_total - live_bytes) as f64) / bps)
                    } else {
                        None
                    }
                } else {
                    None
                }
            });
        }
        dto
    }

    pub fn update_file_progress(&self, p: &StreamProgress) {
        self.files_done.fetch_max(p.files_done, Ordering::Relaxed);
        if let Ok(mut dto) = self.inner.lock() {
            dto.files_done = dto.files_done.max(p.files_done);
            dto.files_total = dto.files_total.max(p.files_total);
            if p.current_file.is_some() {
                dto.current_file = p.current_file.clone();
            }
            dto.bytes_total = dto.bytes_total.max(p.bytes_total);
            dto.bytes_read = dto.bytes_read.max(p.bytes_read);
        }
    }

    pub fn add_chunk_stats(&self, s: &ChunkFlushStats) {
        if let Ok(mut dto) = self.inner.lock() {
            dto.hands_parsed += s.hands_parsed;
            dto.hands_inserted += s.hands_inserted;
            dto.hands_deduped += s.hands_deduped;
            dto.cards_merged += s.cards_merged;
            dto.hands_quarantined += s.hands_quarantined;
            dto.db_size_bytes = s.db_size_bytes;
            let elapsed = self.started_at.elapsed().as_secs_f64();
            dto.elapsed_sec = elapsed;
            let live_fd = self.fast_deduped.load(Ordering::Relaxed);
            let total_done = dto.hands_parsed + dto.hands_quarantined + live_fd;
            dto.hands_per_sec = if elapsed > 0.0 {
                total_done as f64 / elapsed
            } else {
                0.0
            };
        }
    }

    pub fn set_upload_id(&self, upload_id: u32) {
        if let Ok(mut dto) = self.inner.lock() {
            dto.upload_id = Some(upload_id);
        }
    }

    pub fn set_summaries_imported(&self, count: usize) {
        if let Ok(mut dto) = self.inner.lock() {
            dto.summaries_imported = count;
        }
    }

    pub fn add_warning(&self, msg: String) {
        if let Ok(mut dto) = self.inner.lock() {
            if dto.warnings.len() < 20 && !dto.warnings.contains(&msg) {
                dto.warnings.push(msg);
            }
        }
    }

    /// Goes before the warnings about files: the card shows only the first few.
    pub fn report_hidden_seats(&self, hidden_seats: &BTreeMap<String, HiddenSeats>) {
        if let Ok(mut dto) = self.inner.lock() {
            dto.warnings
                .splice(0..0, hidden_seat_warnings(hidden_seats));
        }
    }

    pub fn finish(&self, status: &str, db_size_bytes: u64, error: Option<String>) {
        if let Ok(mut dto) = self.inner.lock() {
            let final_fd = self.fast_deduped.load(Ordering::Relaxed);
            dto.hands_parsed = dto.hands_parsed.saturating_add(final_fd);
            dto.hands_deduped = dto.hands_deduped.saturating_add(final_fd);
            let elapsed = self.started_at.elapsed().as_secs_f64();
            dto.status = status.to_string();
            dto.phase = status.to_string();
            dto.elapsed_sec = elapsed;
            let total_done = dto.hands_parsed + dto.hands_quarantined;
            dto.hands_per_sec = if elapsed > 0.0 {
                total_done as f64 / elapsed
            } else {
                0.0
            };
            dto.instant_hands_per_sec = dto.hands_per_sec;
            dto.eta_sec = None;
            if status == "done" {
                dto.bytes_read = dto.bytes_total;
                dto.files_done = dto.files_total;
                dto.current_file = None;
                if dto.files_total > 0
                    && total_done == 0
                    && dto.summaries_imported == 0
                    && dto.warnings.is_empty()
                {
                    dto.warnings.push(
                        "В выбранных файлах не найдено распознанных раздач.".to_string(),
                    );
                }
            }
            if db_size_bytes > 0 {
                dto.db_size_bytes = db_size_bytes;
            }
            dto.error = error;
        }
    }
}

impl ImportLiveObserver for ImportJobHandle {
    fn on_phase(&self, phase: &str, current_file: Option<&str>) {
        if let Ok(mut dto) = self.inner.lock() {
            dto.phase = phase.to_string();
            if let Some(cf) = current_file {
                dto.current_file = Some(cf.to_string());
            }
        }
    }

    fn on_discovered(&self, files_total: u64, bytes_total: u64) {
        if let Ok(mut dto) = self.inner.lock() {
            dto.files_total = files_total;
            dto.bytes_total = bytes_total;
        }
    }

    fn on_file_started(&self, file_label: &str) {
        // Non-blocking try_lock keeps 16 parallel file workers 100% contention-free!
        if let Ok(mut dto) = self.inner.try_lock() {
            dto.current_file = Some(file_label.to_string());
        }
    }

    fn on_file_finished(&self, files_done: u64) {
        self.files_done.fetch_max(files_done, Ordering::Relaxed);
    }

    fn on_warning(&self, msg: String) {
        self.add_warning(msg);
    }

    fn on_archive_entry_failed(&self, msg: &str) {
        self.add_warning(msg.to_string());
    }
}

pub struct ImportJobManager {
    next_seq: AtomicU64,
    jobs: RwLock<HashMap<String, Arc<ImportJobHandle>>>,
}

impl ImportJobManager {
    pub fn new() -> Self {
        Self {
            next_seq: AtomicU64::new(1),
            jobs: RwLock::new(HashMap::new()),
        }
    }

    pub fn create_job(
        &self,
        path: String,
        store_raw_text: bool,
        initial_db_size: u64,
    ) -> Arc<ImportJobHandle> {
        self.create_job_for_db(String::new(), path, store_raw_text, initial_db_size)
    }

    pub fn create_job_for_db(
        &self,
        db_path: String,
        path: String,
        store_raw_text: bool,
        initial_db_size: u64,
    ) -> Arc<ImportJobHandle> {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let job_id = format!("imp_{seq}");
        let handle = Arc::new(ImportJobHandle {
            job_id: job_id.clone(),
            seq,
            started_at: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            bytes_read: Arc::new(AtomicU64::new(0)),
            live_hands: Arc::new(AtomicU64::new(0)),
            fast_deduped: Arc::new(AtomicU64::new(0)),
            files_done: Arc::new(AtomicU64::new(0)),
            speed_tracker: Mutex::new(SpeedTracker::new()),
            inner: Mutex::new(ImportJobStatusDto {
                job_id: job_id.clone(),
                status: "running".to_string(),
                phase: "indexing".to_string(),
                upload_id: None,
                db_path,
                path,
                store_raw_text,
                files_done: 0,
                files_total: 0,
                current_file: None,
                bytes_read: 0,
                bytes_total: 0,
                hands_parsed: 0,
                hands_inserted: 0,
                hands_deduped: 0,
                cards_merged: 0,
                hands_quarantined: 0,
                summaries_imported: 0,
                hands_per_sec: 0.0,
                instant_hands_per_sec: 0.0,
                elapsed_sec: 0.0,
                eta_sec: None,
                db_size_bytes: initial_db_size,
                warnings: Vec::new(),
                error: None,
            }),
        });
        if let Ok(mut map) = self.jobs.write() {
            map.insert(job_id, handle.clone());
        }
        handle
    }

    pub fn get(&self, job_id: &str) -> Option<Arc<ImportJobHandle>> {
        self.jobs.read().ok().and_then(|m| m.get(job_id).cloned())
    }

    pub fn list(&self) -> Vec<ImportJobStatusDto> {
        let mut handles: Vec<Arc<ImportJobHandle>> = self
            .jobs
            .read()
            .ok()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        handles.sort_by(|a, b| b.seq.cmp(&a.seq));
        handles.into_iter().map(|h| h.snapshot()).collect()
    }

    pub fn cancel_all(&self) {
        if let Ok(map) = self.jobs.read() {
            for h in map.values() {
                h.cancel.store(true, Ordering::Release);
            }
        }
    }
}

impl Default for ImportJobManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_rar_emits_warning_and_quarantine_while_sibling_txt_imports_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "pd_importer_corrupt_rar_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Corrupt .rar file (must NOT be silently skipped as plain text!)
        fs::write(dir.join("broken_pack.rar"), b"Rar!\x1a\x07\x01\x00not_a_valid_rar_payload").unwrap();

        // 2. Valid sibling .txt hand
        let valid_hand = "\
PokerStars Hand #99000111: Hold'em No Limit ($1/$2 USD) - 2026/01/01 12:00:00 UTC
Table 'Test 6-max' 6-max Seat #1 is the button
Seat 1: Hero ($200 in chips)
Seat 2: Villain ($200 in chips)
Hero: posts small blind $1
Villain: posts big blind $2
*** HOLE CARDS ***
Dealt to Hero [As Ah]
Hero: raises $4 to $6
Villain: folds
Uncalled bet ($4) returned to Hero
Hero collected $4 from pot
*** SUMMARY ***
Total pot $4 | Rake $0
";
        fs::write(dir.join("good_hands.txt"), valid_hand).unwrap();

        let mgr = ImportJobManager::new();
        let job = mgr.create_job(dir.display().to_string(), true, 0);
        let mut total_ok = 0usize;
        let mut total_q = 0usize;

        let cancelled = stream_process_paths_with_observer(
            std::slice::from_ref(&dir),
            true,
            4,
            job.cancel.clone(),
            job.bytes_read.clone(),
            Some(job.live_hands.clone()),
            job.as_ref(),
            |p| job.update_file_progress(p),
            |ok, q, _| {
                total_ok += ok.len();
                total_q += q.len();
                Ok(())
            },
        )
        .unwrap();

        let snap = job.snapshot();
        let _ = fs::remove_dir_all(&dir);

        assert!(!cancelled);
        assert_eq!(total_ok, 1, "sibling .txt hand must still import");
        assert_eq!(total_q, 1, "corrupt .rar must emit 1 quarantine entry, never silent drop");
        assert!(
            !snap.warnings.is_empty(),
            "corrupt .rar must produce a visible warning in job status"
        );
    }

    #[test]
    fn utf8_hero_rename_and_oversized_corrupt_sibling_never_panic_or_crash() {
        // Regression test for UTF-8 char-boundary panic on byte index 4 in `replace_hero_in_raw_text`
        let utf8_raw = "\
PokerStars Hand #555: Hold'em No Limit ($1/$2 USD) - 2026/01/01 12:00:00 +aЖc
Seat 1: aБВ ($200 in chips)
Seat 2: Hero ($200 in chips)
Seat 3: 123🔥 ($200 in chips)
Dealt to aБВ [Kh Kd]
Dealt to Hero [As Ah]
aБВ: folds
123🔥: raises $4 to $6
Hero: calls $6
";
        let renamed = crate::handlers_db::replace_hero_in_raw_text(utf8_raw, "HeroAlpha");
        assert!(renamed.contains("Seat 2: HeroAlpha ($200 in chips)"));
        assert!(renamed.contains("Dealt to HeroAlpha [As Ah]"));
        assert!(renamed.contains("HeroAlpha: calls $6"));
        assert!(renamed.contains("Seat 1: aБВ ($200 in chips)"));
        assert!(renamed.contains("123🔥: raises $4 to $6"));

        // Regression test: oversized binary/no-newline sibling file goes cleanly to quarantine
        // while valid hands import cleanly with zero crash!
        let dir = std::env::temp_dir().join(format!(
            "pd_importer_corrupt_line_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        fs::write(dir.join("garbage_no_newlines.txt"), vec![b'Z'; 200 * 1024]).unwrap();
        let valid_hand = "\
PokerStars Hand #99000222: Hold'em No Limit ($1/$2 USD) - 2026/01/01 12:00:00 UTC
Table 'Test 6-max' 6-max Seat #1 is the button
Seat 1: Hero ($200 in chips)
Seat 2: Villain ($200 in chips)
Hero: posts small blind $1
Villain: posts big blind $2
*** HOLE CARDS ***
Dealt to Hero [As Ah]
Hero: raises $4 to $6
Villain: folds
Uncalled bet ($4) returned to Hero
Hero collected $4 from pot
*** SUMMARY ***
Total pot $4 | Rake $0
";
        fs::write(dir.join("good.txt"), valid_hand).unwrap();

        let mgr = ImportJobManager::new();
        let job = mgr.create_job(dir.display().to_string(), true, 0);
        let mut total_ok = 0usize;
        let mut total_q = 0usize;
        let cancelled = stream_process_paths_with_observer(
            std::slice::from_ref(&dir),
            true,
            4,
            job.cancel.clone(),
            job.bytes_read.clone(),
            Some(job.live_hands.clone()),
            job.as_ref(),
            |p| job.update_file_progress(p),
            |ok, q, _| {
                total_ok += ok.len();
                total_q += q.len();
                Ok(())
            },
        )
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(!cancelled);
        assert_eq!(total_ok, 1, "valid hand must import cleanly");
        assert_eq!(total_q, 1, "oversized non-hand file must go to quarantine cleanly");
    }

    #[test]
    fn v5060_unrecognized_format_emits_zero_hand_warning() {
        let dir = std::env::temp_dir().join(format!(
            "pd_importer_unrecognized_warn_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        fs::write(
            dir.join("classic_wpn_unknown.txt"),
            "Game started at: 2026/01/01 12:00:00\nSeat 1: Hero ($100)\n",
        )
        .unwrap();

        let mgr = ImportJobManager::new();
        let job = mgr.create_job(dir.display().to_string(), true, 0);
        let mut total_ok = 0usize;
        let mut total_q = 0usize;
        let cancelled = stream_process_paths_with_observer(
            std::slice::from_ref(&dir),
            true,
            2,
            job.cancel.clone(),
            job.bytes_read.clone(),
            Some(job.live_hands.clone()),
            job.as_ref(),
            |p| job.update_file_progress(p),
            |ok, q, _| {
                total_ok += ok.len();
                total_q += q.len();
                Ok(())
            },
        )
        .unwrap();
        let snap = job.snapshot();
        let _ = fs::remove_dir_all(&dir);

        assert!(!cancelled);
        assert_eq!(total_ok, 0);
        assert_eq!(total_q, 0);
        assert!(
            snap.warnings
                .iter()
                .any(|w| w.contains("не распознано ни одной раздачи")),
            "warnings: {:?}",
            snap.warnings
        );
    }

    #[test]
    fn v5066_order_independent_gg_summaries_and_ps_spin_import() {
        let dir = std::env::temp_dir().join(format!(
            "pd_importer_v5066_spin_sum_{}",
            std::process::id()
        ));
        let db_a = dir.join("hh_first.pddb");
        let db_b = dir.join("summary_first.pddb");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("hh")).unwrap();
        fs::create_dir_all(dir.join("sum")).unwrap();

        let gg_hh = "\
Poker Hand #SG900001: Tournament #326025542, Spin&Gold #4 Hold'em No Limit - Level1(10/20) - 2026/11/09 05:11:51
Table '1' 3-max Seat #1 is the button
Seat 1: Hero (500 in chips)
Seat 2: Villain1 (500 in chips)
Seat 3: Villain2 (500 in chips)
Villain1: posts small blind 10
Villain2: posts big blind 20
*** HOLE CARDS ***
Dealt to Hero [As Ks]
Hero: raises 20 to 40
Villain1: folds
Villain2: calls 20
*** FLOP *** [2c 7d Jh]
Villain2: checks
Hero: bets 30
Villain2: folds
Uncalled bet (30) returned to Hero
Hero collected 90 from pot
*** SUMMARY ***
Total pot 90 | Rake 0
";
        let gg_sum = "\
Tournament #326025542, Spin&Gold #4, Hold'em No Limit
Buy-in: $50
3 Players
Total Prize Pool: $500
Tournament started 2026/11/09 05:11:51
1st : Hero, $400
2nd : Villain1, $100
You finished in 1st place.
";
        let ps_spin_final = "\
PokerStars Hand #259990001: Tournament #390011223, $0.92+$0.08 USD Hold'em No Limit - Level I (10/20) - 2026/11/10 12:00:00 ET
Table '390011223 1' 3-max Seat #1 is the button
Seat 1: Hero (700 in chips)
Seat 2: opp1 (200 in chips)
Hero: posts small blind 10
opp1: posts big blind 20
*** HOLE CARDS ***
Dealt to Hero [Ah Ad]
Hero: raises 680 to 700 and is all-in
opp1: calls 180 and is all-in
Uncalled bet (500) returned to Hero
*** FLOP *** [2s 7c Jd]
*** TURN *** [2s 7c Jd] [4h]
*** RIVER *** [2s 7c Jd 4h] [9c]
*** SHOW DOWN ***
Hero: shows [Ah Ad] (a pair of Aces)
opp1: shows [Kc Qs] (high card King)
Hero collected 400 from pot
opp1 finished the tournament in 2nd place
Hero wins the tournament and receives $2.00 - congratulations!
*** SUMMARY ***
Total pot 400 | Rake 0
Board [2s 7c Jd 4h 9c]
";
        fs::write(dir.join("hh").join("gg_and_ps.txt"), format!("{gg_hh}\n{ps_spin_final}")).unwrap();
        fs::write(dir.join("sum").join("GG20261109 - Tournament #326025542.txt"), gg_sum).unwrap();

        let run_import = |db: &mut pd_storage::Database, path: &Path| -> usize {
            let obs = NoopObserver;
            let collector = SummaryCollector::new(&obs);
            let known = db.get_tournament_summaries_map().unwrap_or_default();
            let cancel = Arc::new(AtomicBool::new(false));
            let bytes = Arc::new(AtomicU64::new(0));
            let upload_id = db
                .begin_streaming_upload(&path.display().to_string(), pd_storage::IngestOptions { store_raw_text: true })
                .unwrap();
            let (cancelled, _, _) = stream_process_paths_with_dedup_in_dir(
                &[path.to_path_buf()],
                true,
                2,
                None,
                cancel,
                bytes,
                None,
                None,
                None,
                &collector,
                |_| {},
                |mut hands, q, _| {
                    enrich_chunk_from_summaries(&mut hands, &known);
                    let prep = db.prepare_upload_chunk(upload_id, hands, q)?;
                    let built = prep.build_segment()?;
                    db.commit_prepared_chunk(built)?;
                    Ok(())
                },
            )
            .unwrap();
            assert!(!cancelled);
            let sums = collector.take_summaries();
            let (saved, _) = finalize_import_summaries(db, sums).unwrap();
            db.finish_streaming_upload(upload_id).unwrap();
            saved
        };

        // 1. HH first, then summaries later -> segments updated in place!
        let mut d1 = pd_storage::Database::open_or_create(&db_a).unwrap();
        let s1_a = run_import(&mut d1, &dir.join("hh"));
        assert_eq!(s1_a, 1, "PS winner line summary captured on HH import");
        let s1_b = run_import(&mut d1, &dir.join("sum"));
        assert_eq!(s1_b, 1, "GG summary .txt imported with 0 quarantine");
        let q = d1.list_quarantine(None, 10, 0).unwrap();
        assert!(q.is_empty(), "unexpected quarantine: {q:?}");
        let h_gg_a = d1.get_hand_by_uid(1).unwrap().unwrap().hand;
        assert_eq!(h_gg_a.format, GameFormat::BlastSpin as u8);
        assert!(h_gg_a.buyin_is_known());
        assert_eq!(h_gg_a.buyin_cents, 5000);
        let h_ps_a = d1.get_hand_by_uid(2).unwrap().unwrap().hand;
        assert_eq!(h_ps_a.format, GameFormat::BlastSpin as u8);
        assert_eq!(h_ps_a.buyin_cents, 100);

        // 2. Summaries first, then HH later -> incoming hands enriched immediately!
        let mut d2 = pd_storage::Database::open_or_create(&db_b).unwrap();
        let s2_a = run_import(&mut d2, &dir.join("sum"));
        assert_eq!(s2_a, 1);
        let s2_b = run_import(&mut d2, &dir.join("hh"));
        assert_eq!(s2_b, 1);
        let h_gg_b = d2.get_hand_by_uid(1).unwrap().unwrap().hand;
        assert!(h_gg_b.buyin_is_known());
        assert_eq!(h_gg_b.buyin_cents, 5000);
        let h_ps_b = d2.get_hand_by_uid(2).unwrap().unwrap().hand;
        assert_eq!(h_ps_b.format, GameFormat::BlastSpin as u8);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5119_wpn_pt4_summary_enriches_hands_in_both_orders_and_on_reimport() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5119_wpn_pt4_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let hh_dir = dir.join("hh");
        let sum_dir = dir.join("sum");
        let db_a = dir.join("a.pddb");
        let db_b = dir.join("b.pddb");
        fs::create_dir_all(&hh_dir).unwrap();
        fs::create_dir_all(&sum_dir).unwrap();

        let wpn_hh = "\
Winning Poker Network Hand #2743443319:  Tournament #34478243, Hold'em No Limit - Level XI (1000/2000 - Ante 250) - 2026/12/03 22:10:00 UTC
Table '34478243 1' 8-max Seat #1 is the button
Seat 1: Hero (50000 in chips)
Seat 2: Villain (50000 in chips)
Hero: posts the ante 250
Villain: posts the ante 250
Hero: posts small blind 1000
Villain: posts big blind 2000
*** HOLE CARDS ***
Dealt to Hero [As Kd]
Hero: folds
Uncalled bet (1000) returned to Villain
Villain collected 2500 from pot
*** SUMMARY ***
Total pot 2500 | Rake 0
Seat 1: Hero (small blind) folded before Flop
Seat 2: Villain (big blind) collected (2500)
";
        let pt4_sum = "\
PokerTracker 4 Tournament Summary
Site: Winning Poker Network
Game: Holdem
Tournament #: 34478243
Started: 2026/12/03 22:00:00
Buyin: $60.00
Fee: $6.00
Prize Pool: $30000.00
Table Type: MTT (8 max) BOUNTY
Tourney Type: No Limit
Players: 500
Place: 1, Player: Villain, Won: $5000.00, Bounty: $500.00,
";
        fs::write(hh_dir.join("wpn.txt"), wpn_hh).unwrap();
        // Also place a duplicate copy of the WPN HH inside `sum_dir` to reproduce real Issue #14 re-import.
        fs::write(sum_dir.join("wpn.txt"), wpn_hh).unwrap();
        fs::write(sum_dir.join("T#34478243 - $60+$6 - 20260312 - Summary.txt"), pt4_sum).unwrap();

        let run_import = |db: &mut pd_storage::Database, path: &Path| -> (usize, u64) {
            let obs = NoopObserver;
            let collector = SummaryCollector::new(&obs);
            let known = db.get_tournament_summaries_map().unwrap_or_default();
            let dedup = Arc::new(db.prepare_dedup_prefilter().unwrap());
            let cancel = Arc::new(AtomicBool::new(false));
            let bytes = Arc::new(AtomicU64::new(0));
            let upload_id = db
                .begin_streaming_upload(
                    &path.display().to_string(),
                    pd_storage::IngestOptions {
                        store_raw_text: true,
                    },
                )
                .unwrap();
            let (cancelled, fast_deduped, _) = stream_process_paths_with_dedup_in_dir(
                &[path.to_path_buf()],
                true,
                2,
                None,
                cancel,
                bytes,
                None,
                None,
                Some(dedup),
                &collector,
                |_| {},
                |mut hands, q, _| {
                    enrich_chunk_from_summaries(&mut hands, &known);
                    let prep = db.prepare_upload_chunk(upload_id, hands, q)?;
                    let built = prep.build_segment()?;
                    db.commit_prepared_chunk(built)?;
                    Ok(())
                },
            )
            .unwrap();
            assert!(!cancelled);
            let sums = collector.take_summaries();
            let (saved, _) = finalize_import_summaries(db, sums).unwrap();
            db.finish_streaming_upload(upload_id).unwrap();
            (saved, fast_deduped)
        };

        // 1. HH first -> then re-import folder containing duplicate HH + PT4 Summary
        let mut d1 = pd_storage::Database::open_or_create(&db_a).unwrap();
        assert_eq!(run_import(&mut d1, &hh_dir), (0, 0));
        let h_before = d1.get_hand_by_uid(1).unwrap().unwrap().hand;
        assert_eq!(h_before.format, GameFormat::Mtt as u8);
        assert!(!h_before.buyin_is_known());

        assert_eq!(run_import(&mut d1, &sum_dir), (1, 1));
        assert!(d1.list_quarantine(None, 10, 0).unwrap().is_empty());
        assert_eq!(d1.stats_summary().unwrap().total_hands, 1);
        let h_after = d1.get_hand_by_uid(1).unwrap().unwrap().hand;
        assert_eq!(h_after.format, GameFormat::Pko as u8);
        assert_ne!(h_after.flags & hand_flags::HAS_PKO, 0);
        assert!(h_after.buyin_is_known());
        assert_eq!(h_after.buyin_cents, 6600);
        assert_eq!(h_after.buyin_currency, pd_model::Currency::Usd as u8);

        // 2. Summary folder (with HH) fresh import -> already enriched immediately
        let mut d2 = pd_storage::Database::open_or_create(&db_b).unwrap();
        assert_eq!(run_import(&mut d2, &sum_dir), (1, 0));
        assert_eq!(run_import(&mut d2, &hh_dir), (0, 1));
        let h_b = d2.get_hand_by_uid(1).unwrap().unwrap().hand;
        assert_eq!(h_b.format, GameFormat::Pko as u8);
        assert_ne!(h_b.flags & hand_flags::HAS_PKO, 0);
        assert!(h_b.buyin_is_known());
        assert_eq!(h_b.buyin_cents, 6600);

        let _ = fs::remove_dir_all(&dir);
    }
}
