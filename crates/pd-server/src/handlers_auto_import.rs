use crate::dto::strip_windows_unc_prefix_str;
use crate::error::{ApiError, ApiResult};
use crate::handlers_db::{
    apply_hero_rename_to_chunk, push_hero_nick_preset, sanitize_hero_rename_nick,
};
use crate::importer::{
    stream_process_paths_with_dedup_and_rename_in_dir, DbImportTmpGuard, ImportLiveObserver,
};
use crate::state::AppState;
use axum::extract::{Path as AxumPath, State};
use axum::Json;
use pd_storage::{IngestOptions, SETTING_AUTO_IMPORT_CONFIG, SETTING_AUTO_IMPORT_SEEN};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_SEEN_ENTRIES: usize = 50_000;
const MAX_WALK_DEPTH: usize = 6;
const BACKGROUND_IMPORT_THREADS: usize = 2;
const LIVE_FILE_DEBOUNCE_SECS: i64 = 2;
/// Refuse implicit (`target_db_path == None`) auto-import into massive mining DBs (> 10M hands)
/// so we never load multi-GB `dedup.idx` or mix Hero hands into a mining archive!
const IMPLICIT_AUTO_IMPORT_MAX_DB_HANDS: u64 = 10_000_000;

fn default_true() -> bool {
    true
}

fn default_poll_secs() -> u64 {
    15
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutoImportFolderConfig {
    pub id: String,
    pub path: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional target `.pddb` path. When `Some`, this folder only auto-imports while that DB is active.
    /// When `None`, imports into whichever database is currently active.
    #[serde(default)]
    pub target_db_path: Option<String>,
    #[serde(default = "default_true")]
    pub store_raw_text: bool,
    /// Optional Hero rename nick for anonymous GG / CoinPoker originals dropped into this folder.
    #[serde(default)]
    pub rename_hero_to: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutoImportConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_poll_secs")]
    pub poll_interval_secs: u64,
    #[serde(default)]
    pub folders: Vec<AutoImportFolderConfig>,
}

impl Default for AutoImportConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            poll_interval_secs: default_poll_secs(),
            folders: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct FolderRuntimeStats {
    pub exists: bool,
    pub last_scan_at: Option<i64>,
    pub last_import_at: Option<i64>,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    pub cards_merged: u64,
    pub files_processed: u64,
    pub last_error: Option<String>,
    /// Hands of this folder that the active database keeps under a hidden GG id. Not an error: the
    /// files count as imported.
    pub notice: Option<String>,
    /// What `notice` is made from, by database uuid.
    #[serde(skip)]
    pub hidden_seats: HashMap<String, BTreeMap<String, pd_storage::HiddenSeats>>,
}

impl FolderRuntimeStats {
    fn refresh_notice(&mut self, db_uuid: &str) {
        self.notice = self
            .hidden_seats
            .get(db_uuid)
            .map(|seats| crate::importer::hidden_seat_warnings(seats).join(". "));
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AutoImportRuntimeDto {
    pub scanning: bool,
    pub last_scan_at: Option<i64>,
    pub last_import_at: Option<i64>,
    pub session_hands_inserted: u64,
    pub session_hands_deduped: u64,
    pub session_cards_merged: u64,
    pub session_files_processed: u64,
    pub last_error: Option<String>,
    pub revision: u64,
    pub folder_stats: HashMap<String, FolderRuntimeStats>,
}

type SeenMap = HashMap<String, [u64; 2]>; // key -> [size_bytes, mtime_nanos]

pub struct AutoImportRuntime {
    pub scanning: AtomicBool,
    pub shutdown: Arc<AtomicBool>,
    pub status: Mutex<AutoImportRuntimeDto>,
    pub id_seq: AtomicU64,
    /// Active `run_auto_import_cycle` workers count + idle condition variable for bounded shutdown join.
    active_workers: Mutex<usize>,
    worker_idle_cv: Condvar,
    /// In-memory cache of `config.sqlite::auto_import_seen` so background polls never re-parse
    /// tens of thousands of JSON entries from SQLite every 15 seconds.
    pub seen_cache: Mutex<Option<SeenMap>>,
    /// Fast pre-`canonicalize()` cache: `"v2|{db_uuid}|{db_key}|{watch_id}" -> (raw_path -> [size_bytes, mtime_nanos])`.
    pub raw_seen_fast: Mutex<HashMap<String, HashMap<String, [u64; 2]>>>,
}

impl Default for AutoImportRuntime {
    fn default() -> Self {
        Self {
            scanning: AtomicBool::new(false),
            shutdown: Arc::new(AtomicBool::new(false)),
            status: Mutex::new(AutoImportRuntimeDto::default()),
            id_seq: AtomicU64::new(1),
            active_workers: Mutex::new(0),
            worker_idle_cv: Condvar::new(),
            seen_cache: Mutex::new(None),
            raw_seen_fast: Mutex::new(HashMap::new()),
        }
    }
}

impl AutoImportRuntime {
    /// Blocks until every active `run_auto_import_cycle` worker exits or `deadline` expires.
    pub fn wait_idle_by(&self, deadline: Instant) -> bool {
        let mut count = self.active_workers.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let wait_dur = deadline.saturating_duration_since(now);
            let (guard, timeout_res) = self
                .worker_idle_cv
                .wait_timeout(count, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            count = guard;
            if *count > 0 && timeout_res.timed_out() {
                return false;
            }
        }
        true
    }
}

struct ActiveAutoImportGuard<'a> {
    rt: &'a AutoImportRuntime,
}

impl<'a> ActiveAutoImportGuard<'a> {
    fn enter(rt: &'a AutoImportRuntime) -> Self {
        let mut count = rt.active_workers.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_add(1);
        Self { rt }
    }
}

impl Drop for ActiveAutoImportGuard<'_> {
    fn drop(&mut self) {
        let mut count = self
            .rt
            .active_workers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.rt.worker_idle_cv.notify_all();
        }
    }
}

#[derive(Serialize)]
pub struct AutoImportStatusResponse {
    pub config: AutoImportConfig,
    pub status: AutoImportRuntimeDto,
    pub active_db_path: Option<String>,
}

#[derive(Serialize)]
pub struct ScanNowResponse {
    pub ran: bool,
    pub skipped_reason: Option<String>,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    pub cards_merged: u64,
    pub files_processed: u64,
    pub status: AutoImportRuntimeDto,
}

#[derive(Deserialize, Default)]
pub struct UpdateAutoImportConfigRequest {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub poll_interval_secs: Option<u64>,
    #[serde(default)]
    pub folders: Option<Vec<AutoImportFolderConfig>>,
}

#[derive(Deserialize)]
pub struct UpsertWatchFolderRequest {
    #[serde(default)]
    pub id: Option<String>,
    pub path: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Pass `Some("")` or `None` to bind to any active DB, or a `.pddb` path to restrict to that DB.
    #[serde(default)]
    pub target_db_path: Option<String>,
    #[serde(default = "default_true")]
    pub store_raw_text: bool,
    #[serde(default)]
    pub rename_hero_to: Option<String>,
    #[serde(default)]
    pub auto_enable_master: Option<bool>,
}

#[derive(Deserialize, Default)]
pub struct ScanNowRequest {
    #[serde(default = "default_true")]
    pub force_immediate: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct DetectedRoomFolderDto {
    pub path: String,
    pub label: String,
    pub room_hint: String,
    pub already_added: bool,
    pub suggests_hero_rename: bool,
}

#[derive(Serialize)]
pub struct DiscoverRoomFoldersResponse {
    pub detected: Vec<DetectedRoomFolderDto>,
}

fn norm_path_key(p: &str) -> String {
    let cleaned = strip_windows_unc_prefix_str(p.trim());
    let pb = PathBuf::from(&cleaned);
    let canon = std::fs::canonicalize(&pb)
        .map(|c| strip_windows_unc_prefix_str(&c.display().to_string()))
        .unwrap_or(cleaned);
    #[cfg(windows)]
    {
        canon
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        canon.trim_end_matches('/').to_string()
    }
}

pub fn load_auto_import_config(state: &AppState) -> AutoImportConfig {
    let raw = state
        .global_config
        .lock()
        .ok()
        .and_then(|cfg| cfg.get_setting(SETTING_AUTO_IMPORT_CONFIG).ok().flatten());
    match raw {
        Some(s) if !s.trim().is_empty() => {
            let mut cfg: AutoImportConfig = serde_json::from_str(&s).unwrap_or_default();
            cfg.poll_interval_secs = cfg.poll_interval_secs.clamp(5, 300);
            cfg
        }
        _ => AutoImportConfig::default(),
    }
}

fn save_auto_import_config(state: &AppState, cfg_val: &AutoImportConfig) -> ApiResult<()> {
    let json = serde_json::to_string(cfg_val)?;
    let mut cfg = state
        .global_config
        .lock()
        .map_err(|_| ApiError::internal("global config lock poisoned"))?;
    cfg.set_setting(SETTING_AUTO_IMPORT_CONFIG, &json)?;
    Ok(())
}

fn load_seen_map_from_sqlite(state: &AppState) -> SeenMap {
    let raw = state
        .global_config
        .lock()
        .ok()
        .and_then(|cfg| cfg.get_setting(SETTING_AUTO_IMPORT_SEEN).ok().flatten());
    match raw {
        Some(s) if !s.trim().is_empty() => {
            let mut m: SeenMap = serde_json::from_str(&s).unwrap_or_default();
            // Upgrade cleanly from v1 path-only keys to v2 db_uuid+mtime_ns keys.
            m.retain(|k, _| k.starts_with("v2|"));
            m
        }
        _ => HashMap::new(),
    }
}

fn ensure_seen_cache_loaded(state: &AppState) {
    if let Ok(mut guard) = state.auto_import.seen_cache.lock() {
        if guard.is_none() {
            *guard = Some(load_seen_map_from_sqlite(state));
        }
    }
}

fn save_seen_map(state: &AppState, seen: &mut SeenMap) {
    if seen.len() > MAX_SEEN_ENTRIES {
        // Evict oldest mtime entries cleanly to keep config.sqlite tiny
        let mut entries: Vec<(String, [u64; 2])> = seen.drain().collect();
        entries.sort_unstable_by(|a, b| b.1[1].cmp(&a.1[1]));
        entries.truncate(MAX_SEEN_ENTRIES * 4 / 5);
        for (k, v) in entries {
            seen.insert(k, v);
        }
    }
    if let Ok(json) = serde_json::to_string(seen) {
        if let Ok(mut cfg) = state.global_config.lock() {
            let _ = cfg.set_setting(SETTING_AUTO_IMPORT_SEEN, &json);
        }
    }
}

fn is_watchable_hand_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower.starts_with('.') || lower.starts_with("~$") || lower.contains("__macosx") {
        return false;
    }
    if lower.ends_with(".tmp")
        || lower.ends_with(".part")
        || lower.ends_with(".crdownload")
        || lower.ends_with(".download")
    {
        return false;
    }
    matches!(
        Path::new(&lower).extension().and_then(|e| e.to_str()),
        Some("txt" | "xml" | "hh" | "log" | "ots" | "zip" | "rar" | "7z" | "gz")
    )
}

fn file_fp_from_meta(meta: &std::fs::Metadata) -> [u64; 2] {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(u64::MAX as u128) as u64)
        .unwrap_or(0);
    [meta.len(), mtime_ns]
}

struct ChangedWatchFile {
    path: PathBuf,
    seen_key: String,
    raw_path_key: Option<String>,
    fp: [u64; 2],
}

fn collect_changed_files(
    root: &Path,
    db_uuid_str: &str,
    db_key_str: &str,
    watch_id: &str,
    seen: &SeenMap,
    raw_fast_scope: &mut HashMap<String, [u64; 2]>,
    now_secs: i64,
    debounce_secs: i64,
) -> Vec<ChangedWatchFile> {
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                if depth < MAX_WALK_DEPTH {
                    if let Some(dn) = p.file_name().and_then(|s| s.to_str()) {
                        if !dn.starts_with('.') && !dn.eq_ignore_ascii_case("__macosx") {
                            stack.push((p, depth + 1));
                        }
                    }
                }
                continue;
            }
            if !meta.is_file() || meta.len() == 0 || !is_watchable_hand_file(&p) {
                continue;
            }
            let fp = file_fp_from_meta(&meta);
            let mtime = (fp[1] / 1_000_000_000) as i64;
            if debounce_secs > 0 && (now_secs - mtime).abs() < debounce_secs {
                // Skip file actively being written/copied right now; next tick will pick it up cleanly
                continue;
            }
            // Fast pre-`canonicalize()` check: zero syscalls & zero allocations for unchanged files!
            let raw_str_opt = p.to_str();
            if let Some(raw_str) = raw_str_opt {
                if raw_fast_scope.get(raw_str).copied() == Some(fp) {
                    continue;
                }
            }
            let key = format!(
                "v2|{db_uuid_str}|{db_key_str}|{watch_id}|{}",
                norm_path_key(&p.display().to_string())
            );
            if seen.get(&key).copied() == Some(fp) {
                if let Some(raw_str) = raw_str_opt {
                    if raw_fast_scope.len() < MAX_SEEN_ENTRIES {
                        raw_fast_scope.insert(raw_str.to_string(), fp);
                    }
                }
                continue;
            }
            // Verify the file is not OS-locked (e.g. exclusive write handle from poker client)
            // and that its `(size, mtime)` is stable across open before queueing for import!
            let Ok(file) = std::fs::File::open(&p) else {
                continue;
            };
            let Ok(md_open) = file.metadata() else {
                continue;
            };
            if file_fp_from_meta(&md_open) != fp {
                continue;
            }
            drop(file);
            out.push(ChangedWatchFile {
                raw_path_key: raw_str_opt.map(str::to_string),
                path: p,
                seen_key: key,
                fp,
            });
        }
    }
    // Sort oldest mtime first so chronological sessions import in order
    out.sort_unstable_by_key(|f| f.fp[1]);
    out
}

struct AutoImportObs {
    shutdown: Arc<AtomicBool>,
    job_cancel: Arc<AtomicBool>,
    warnings: Mutex<Vec<String>>,
    no_hands_msg: Mutex<Option<String>>,
    entry_failed_msgs: Mutex<Vec<String>>,
}

impl AutoImportObs {
    fn new(shutdown: Arc<AtomicBool>, job_cancel: Arc<AtomicBool>) -> Self {
        Self {
            shutdown,
            job_cancel,
            warnings: Mutex::new(Vec::new()),
            no_hands_msg: Mutex::new(None),
            entry_failed_msgs: Mutex::new(Vec::new()),
        }
    }

    fn sync_shutdown(&self) {
        if self.shutdown.load(Ordering::Relaxed) {
            self.job_cancel.store(true, Ordering::Relaxed);
        }
    }

    fn take_warnings(&self) -> Vec<String> {
        self.warnings
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }

    fn take_no_hands_msg(&self) -> Option<String> {
        self.no_hands_msg.lock().ok().and_then(|mut g| g.take())
    }

    fn take_entry_failed_msgs(&self) -> Vec<String> {
        self.entry_failed_msgs
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

impl ImportLiveObserver for AutoImportObs {
    fn on_phase(&self, _: &str, _: Option<&str>) {
        self.sync_shutdown();
    }
    fn on_discovered(&self, _: u64, _: u64) {
        self.sync_shutdown();
    }
    fn on_file_started(&self, _: &str) {
        self.sync_shutdown();
    }
    fn on_file_finished(&self, _: u64) {
        self.sync_shutdown();
    }
    fn on_warning(&self, msg: String) {
        if let Ok(mut g) = self.warnings.lock() {
            if g.len() < 128 {
                g.push(msg);
            }
        }
    }
    fn on_no_hands_recognised(&self, msg: &str) {
        if let Ok(mut g) = self.no_hands_msg.lock() {
            *g = Some(msg.to_string());
        }
    }
    fn on_archive_entry_failed(&self, msg: &str) {
        self.on_warning(msg.to_string());
        if let Ok(mut g) = self.entry_failed_msgs.lock() {
            g.push(msg.to_string());
        }
    }
}

pub struct CycleSummary {
    pub ran: bool,
    pub skipped_reason: Option<String>,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    pub cards_merged: u64,
    pub files_processed: u64,
}

/// Execute one bounded incremental auto-import pass over all enabled watch folders.
/// Safe to call from both the background tokio worker and `POST /api/auto-import/scan-now`.
pub fn run_auto_import_cycle(state: &Arc<AppState>, force_immediate: bool) -> CycleSummary {
    let _worker_guard = ActiveAutoImportGuard::enter(&state.auto_import);
    if state.auto_import.shutdown.load(Ordering::Acquire) {
        return CycleSummary {
            ran: false,
            skipped_reason: Some("server shutting down".to_string()),
            hands_inserted: 0,
            hands_deduped: 0,
            cards_merged: 0,
            files_processed: 0,
        };
    }
    let cfg = load_auto_import_config(state);
    if !force_immediate && !cfg.enabled {
        return CycleSummary {
            ran: false,
            skipped_reason: Some("auto-import disabled".to_string()),
            hands_inserted: 0,
            hands_deduped: 0,
            cards_merged: 0,
            files_processed: 0,
        };
    }
    let enabled_folders: Vec<AutoImportFolderConfig> = cfg
        .folders
        .into_iter()
        .filter(|f| f.enabled && !f.path.trim().is_empty())
        .collect();
    if enabled_folders.is_empty() {
        return CycleSummary {
            ran: false,
            skipped_reason: Some("no enabled watch folders".to_string()),
            hands_inserted: 0,
            hands_deduped: 0,
            cards_merged: 0,
            files_processed: 0,
        };
    }

    let Ok((active_db_path, db_arc)) = state.active_db() else {
        return CycleSummary {
            ran: false,
            skipped_reason: Some("no active database".to_string()),
            hands_inserted: 0,
            hands_deduped: 0,
            cards_merged: 0,
            files_processed: 0,
        };
    };

    if state
        .auto_import
        .scanning
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return CycleSummary {
            ran: false,
            skipped_reason: Some("scan already in progress".to_string()),
            hands_inserted: 0,
            hands_deduped: 0,
            cards_merged: 0,
            files_processed: 0,
        };
    }

    struct ScanReset<'a>(&'a Arc<AppState>);
    impl Drop for ScanReset<'_> {
        fn drop(&mut self) {
            self.0.auto_import.scanning.store(false, Ordering::SeqCst);
            if let Ok(mut st) = self.0.auto_import.status.lock() {
                st.scanning = false;
            }
        }
    }
    let _reset = ScanReset(state);

    // Never interfere with a manual import or compaction on the active DB!
    let Ok(import_guard) = state.try_acquire_import_lock(&active_db_path) else {
        return CycleSummary {
            ran: false,
            skipped_reason: Some("manual import active on this database".to_string()),
            hands_inserted: 0,
            hands_deduped: 0,
            cards_merged: 0,
            files_processed: 0,
        };
    };

    if let Ok(mut st) = state.auto_import.status.lock() {
        st.scanning = true;
        st.last_error = None;
    }

    let active_db_norm = norm_path_key(&active_db_path.display().to_string());
    let (active_db_hands, active_db_uuid) = db_arc
        .read()
        .map(|db| (db.fast_live_hand_count(), db.db_uuid().to_string()))
        .unwrap_or_else(|_| (state.get_cached_db_hands(&active_db_path), String::new()));
    if let Ok(mut st) = state.auto_import.status.lock() {
        for entry in st.folder_stats.values_mut() {
            entry.refresh_notice(&active_db_uuid);
        }
    }
    let now = now_unix_secs();
    let debounce = if force_immediate {
        0
    } else {
        LIVE_FILE_DEBOUNCE_SECS
    };
    ensure_seen_cache_loaded(state);
    let mut seen_dirty = false;
    let mut skipped_large_db_implicit = 0usize;
    let mut eligible_folders_checked = 0usize;

    let mut total_inserted = 0u64;
    let mut total_deduped = 0u64;
    let mut total_merged = 0u64;
    let mut total_files = 0u64;

    for folder in enabled_folders {
        if state.auto_import.shutdown.load(Ordering::Relaxed) {
            break;
        }
        let explicit_target = folder
            .target_db_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(target) = explicit_target {
            if norm_path_key(target) != active_db_norm {
                continue;
            }
        } else if active_db_hands > IMPLICIT_AUTO_IMPORT_MAX_DB_HANDS {
            // Never implicitly auto-import into a giant (>10M hand) mining database!
            skipped_large_db_implicit += 1;
            if let Ok(mut st) = state.auto_import.status.lock() {
                let entry = st.folder_stats.entry(folder.id.clone()).or_default();
                entry.exists = Path::new(folder.path.trim()).is_dir();
                entry.last_scan_at = Some(now);
                entry.last_error = Some(
                    "Пропущено для базы >10M рук — привяжите папку к конкретной базе.".to_string(),
                );
            }
            continue;
        }
        eligible_folders_checked += 1;
        let dir_path = PathBuf::from(folder.path.trim());
        let exists = dir_path.is_dir();
        if !exists {
            if let Ok(mut st) = state.auto_import.status.lock() {
                let entry = st.folder_stats.entry(folder.id.clone()).or_default();
                entry.exists = false;
                entry.last_scan_at = Some(now);
                entry.last_error = Some("folder not found".to_string());
            }
            continue;
        }

        let scope_key = format!("v2|{active_db_uuid}|{active_db_norm}|{}", folder.id);
        let changed = {
            let seen_guard = state
                .auto_import
                .seen_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut raw_fast_guard = state
                .auto_import
                .raw_seen_fast
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let total_fast_entries: usize = raw_fast_guard.values().map(HashMap::len).sum();
            if total_fast_entries > MAX_SEEN_ENTRIES * 2 {
                raw_fast_guard.clear();
            }
            let raw_scope = raw_fast_guard.entry(scope_key.clone()).or_default();
            let empty_map = HashMap::new();
            let seen_ref = seen_guard.as_ref().unwrap_or(&empty_map);
            collect_changed_files(
                &dir_path,
                &active_db_uuid,
                &active_db_norm,
                &folder.id,
                seen_ref,
                raw_scope,
                now,
                debounce,
            )
        };
        if changed.is_empty() {
            if let Ok(mut st) = state.auto_import.status.lock() {
                let entry = st.folder_stats.entry(folder.id.clone()).or_default();
                entry.exists = true;
                entry.last_scan_at = Some(now);
                entry.last_error = None;
            }
            continue;
        }

        let src_paths: Vec<PathBuf> = changed.iter().map(|f| f.path.clone()).collect();
        let file_count = src_paths.len() as u64;
        let source_label = format!(
            "AutoImport: {} ({} files)",
            strip_windows_unc_prefix_str(folder.path.trim()),
            file_count
        );
        let rename_hero = folder
            .rename_hero_to
            .as_deref()
            .map(sanitize_hero_rename_nick)
            .filter(|s| !s.is_empty());

        let prep: Result<(u32, Arc<pd_storage::DedupReadHandle>, Arc<HashMap<(u8, u64), pd_storage::TournamentSummaryRecord>>), String> = (|| {
            let mut db = db_arc
                .write()
                .map_err(|_| "db lock poisoned".to_string())?;
            if state.auto_import.shutdown.load(Ordering::Acquire) {
                return Err("auto-import shutting down".to_string());
            }
            let uid = db
                .begin_streaming_upload(
                    &source_label,
                    IngestOptions {
                        store_raw_text: folder.store_raw_text,
                    },
                )
                .map_err(|e| e.to_string())?;
            let prefilter = match db.prepare_dedup_prefilter() {
                Ok(pf) => pf,
                Err(e) => {
                    let _ = db.cancel_streaming_upload(uid, false);
                    return Err(e.to_string());
                }
            };
            let known_sums = Arc::new(db.get_tournament_summaries_map().unwrap_or_default());
            Ok((uid, Arc::new(prefilter), known_sums))
        })();

        let (upload_id, dedup_handle, known_summaries) = match prep {
            Ok(v) => v,
            Err(err_msg) => {
                if state.auto_import.shutdown.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(mut st) = state.auto_import.status.lock() {
                    st.last_error = Some(err_msg.clone());
                    let entry = st.folder_stats.entry(folder.id.clone()).or_default();
                    entry.exists = true;
                    entry.last_scan_at = Some(now);
                    entry.last_error = Some(err_msg);
                }
                continue;
            }
        };

        let job_cancel = Arc::new(AtomicBool::new(false));
        let shutdown_flag = Arc::clone(&state.auto_import.shutdown);
        let bytes_counter = Arc::new(AtomicU64::new(0));
        let tmp_guard = DbImportTmpGuard::for_db(&active_db_path);
        let state_bg = state.clone();
        let db_path_cl = active_db_path.clone();
        let db_arc_cl = db_arc.clone();
        let obs = AutoImportObs::new(Arc::clone(&shutdown_flag), Arc::clone(&job_cancel));
        let collector = crate::importer::SummaryCollector::new(&obs);
        let shutdown_prog = Arc::clone(&shutdown_flag);
        let job_cancel_prog = Arc::clone(&job_cancel);
        let shutdown_chunk = Arc::clone(&shutdown_flag);
        let job_cancel_chunk = Arc::clone(&job_cancel);

        let rename_gg_hero = rename_hero
            .as_deref()
            .is_some_and(|n| !n.is_empty() && !n.eq_ignore_ascii_case("hero"));
        let stream_res = stream_process_paths_with_dedup_and_rename_in_dir(
            &src_paths,
            folder.store_raw_text,
            BACKGROUND_IMPORT_THREADS,
            Some(tmp_guard.path()),
            Arc::clone(&job_cancel),
            bytes_counter,
            None,
            None,
            Some(dedup_handle),
            &collector,
            rename_gg_hero,
            move |_| {
                if shutdown_prog.load(Ordering::Relaxed) {
                    job_cancel_prog.store(true, Ordering::Relaxed);
                }
            },
            move |mut canonical_hands, quarantined, _prog| {
                if shutdown_chunk.load(Ordering::Acquire) {
                    job_cancel_chunk.store(true, Ordering::Release);
                    return Err(anyhow::anyhow!("auto-import shutting down"));
                }
                apply_hero_rename_to_chunk(&mut canonical_hands, rename_hero.as_deref());
                if !known_summaries.is_empty() {
                    crate::importer::enrich_chunk_from_summaries(
                        &mut canonical_hands,
                        &known_summaries,
                    );
                }
                let prepared = {
                    let mut db = db_arc_cl
                        .write()
                        .map_err(|_| anyhow::anyhow!("db lock poisoned"))?;
                    if shutdown_chunk.load(Ordering::Acquire) {
                        job_cancel_chunk.store(true, Ordering::Release);
                        return Err(anyhow::anyhow!("auto-import shutting down"));
                    }
                    db.prepare_upload_chunk(upload_id, canonical_hands, quarantined)?
                };
                let built = prepared.build_segment()?;
                commit_built_chunk_unless_shutting_down(
                    &db_arc_cl,
                    built,
                    &shutdown_chunk,
                    &job_cancel_chunk,
                    &state_bg,
                    &db_path_cl,
                )?;
                Ok(())
            },
        );

        let collected_sums = collector.take_summaries();
        match stream_res {
            Ok((cancelled, fast_deduped, fast_rooms)) => {
                let finish_res: anyhow::Result<Option<pd_storage::UploadReceipt>> = (|| {
                    let mut db = db_arc
                        .write()
                        .map_err(|_| anyhow::anyhow!("db lock poisoned"))?;
                    let cancelled = cancelled || state.auto_import.shutdown.load(Ordering::Acquire);
                    let mut post_err: Option<anyhow::Error> = None;
                    if fast_deduped > 0 {
                        if let Err(e) = db.record_fast_deduped(upload_id, fast_deduped, &fast_rooms)
                        {
                            post_err.get_or_insert_with(|| anyhow::anyhow!(e));
                        }
                    }
                    if !cancelled && post_err.is_none() {
                        if let Err(e) =
                            crate::importer::finalize_import_summaries(&mut db, collected_sums)
                        {
                            post_err.get_or_insert_with(|| anyhow::anyhow!(e));
                        }
                    }
                    let res = if cancelled || post_err.is_some() {
                        let _ = db.cancel_streaming_upload(upload_id, false);
                        match post_err {
                            Some(e) => Err(e),
                            None => Ok(None),
                        }
                    } else {
                        db.finish_streaming_upload(upload_id)
                            .map(Some)
                            .map_err(|e| anyhow::anyhow!(e))
                    };
                    state.update_cached_db_meta(
                        &active_db_path,
                        db.fast_live_hand_count(),
                        Some(db.db_snapshot_sig()),
                    );
                    res
                })();
                match finish_res {
                    Ok(Some(receipt)) => {
                        let warnings = obs.take_warnings();
                        let no_hands_msg = obs.take_no_hands_msg();
                        let entry_failed_msgs = obs.take_entry_failed_msgs();
                        let failure_warnings: Vec<&String> = warnings
                            .iter()
                            .filter(|w| no_hands_msg.as_ref() != Some(*w))
                            .filter(|w| !entry_failed_msgs.contains(*w))
                            .collect();
                        let batch_has_unattributed_warning = !failure_warnings.is_empty()
                            && failure_warnings.iter().any(|w| {
                                !changed.iter().any(|f| {
                                    f.path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .is_some_and(|fnm| !fnm.is_empty() && w.contains(fnm))
                                })
                            });
                        if !batch_has_unattributed_warning {
                            let mut seen_guard = state
                                .auto_import
                                .seen_cache
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            let mut raw_fast_guard = state
                                .auto_import
                                .raw_seen_fast
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            let seen_map = seen_guard.get_or_insert_with(HashMap::new);
                            let raw_scope = raw_fast_guard.entry(scope_key.clone()).or_default();
                            for item in &changed {
                                let file_warned = item
                                    .path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .is_some_and(|fnm| {
                                        !fnm.is_empty()
                                            && failure_warnings.iter().any(|w| w.contains(fnm))
                                    });
                                if file_warned {
                                    continue;
                                }
                                // Only mark `seen` if the file remained unchanged on disk during import!
                                let still_stable = std::fs::metadata(&item.path)
                                    .ok()
                                    .is_some_and(|md| file_fp_from_meta(&md) == item.fp);
                                if still_stable {
                                    seen_map.insert(item.seen_key.clone(), item.fp);
                                    if let Some(ref rk) = item.raw_path_key {
                                        if raw_scope.len() < MAX_SEEN_ENTRIES {
                                            raw_scope.insert(rk.clone(), item.fp);
                                        }
                                    }
                                    seen_dirty = true;
                                }
                            }
                        }
                        total_inserted += receipt.hands_inserted;
                        total_deduped += receipt.hands_deduped;
                        total_merged += receipt.cards_merged;
                        total_files += file_count;
                        let imported_now = now_unix_secs();
                        let first_warn = warnings.first().cloned();
                        if let Ok(mut st) = state.auto_import.status.lock() {
                            let entry = st.folder_stats.entry(folder.id.clone()).or_default();
                            entry.exists = true;
                            entry.last_scan_at = Some(imported_now);
                            entry.files_processed += file_count;
                            entry.hands_inserted += receipt.hands_inserted;
                            entry.hands_deduped += receipt.hands_deduped;
                            entry.cards_merged += receipt.cards_merged;
                            entry.last_error = first_warn;
                            for (player, seats) in receipt.hidden_seats {
                                let known = entry
                                    .hidden_seats
                                    .entry(active_db_uuid.clone())
                                    .or_default();
                                known.entry(player).or_default().merge(seats);
                            }
                            entry.refresh_notice(&active_db_uuid);
                            if receipt.hands_inserted > 0 || receipt.cards_merged > 0 {
                                entry.last_import_at = Some(imported_now);
                            }
                        }
                    }
                    Ok(None) => {
                        // Cooperative cancellation: NEVER mark unprocessed files as seen.
                        if let Ok(mut st) = state.auto_import.status.lock() {
                            let entry = st.folder_stats.entry(folder.id.clone()).or_default();
                            entry.exists = true;
                            entry.last_scan_at = Some(now);
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if let Ok(mut st) = state.auto_import.status.lock() {
                            st.last_error = Some(msg.clone());
                            let entry = st.folder_stats.entry(folder.id.clone()).or_default();
                            entry.exists = true;
                            entry.last_scan_at = Some(now);
                            entry.last_error = Some(msg);
                        }
                    }
                }
            }
            Err(err) => {
                if let Ok(mut db) = db_arc.write() {
                    let rollback = !state.auto_import.shutdown.load(Ordering::Acquire);
                    let _ = db.cancel_streaming_upload(upload_id, rollback);
                    state.update_cached_db_meta(
                        &active_db_path,
                        db.fast_live_hand_count(),
                        Some(db.db_snapshot_sig()),
                    );
                }
                if !state.auto_import.shutdown.load(Ordering::Acquire) {
                    let msg = err.to_string();
                    if let Ok(mut st) = state.auto_import.status.lock() {
                        st.last_error = Some(msg.clone());
                        let entry = st.folder_stats.entry(folder.id.clone()).or_default();
                        entry.exists = true;
                        entry.last_scan_at = Some(now);
                        entry.last_error = Some(msg);
                    }
                }
            }
        }
    }

    drop(import_guard);

    if seen_dirty {
        if let Ok(mut guard) = state.auto_import.seen_cache.lock() {
            if let Some(ref mut seen) = *guard {
                save_seen_map(state, seen);
            }
        }
    }

    if eligible_folders_checked == 0 && skipped_large_db_implicit > 0 {
        return CycleSummary {
            ran: false,
            skipped_reason: Some(
                "active database exceeds 10M hands; bind watch folders to a target database"
                    .to_string(),
            ),
            hands_inserted: 0,
            hands_deduped: 0,
            cards_merged: 0,
            files_processed: 0,
        };
    }

    let finished_at = now_unix_secs();
    if total_inserted > 0 || total_merged > 0 {
        // Invalidate stale popup/inspect caches for this DB so fresh hands show up immediately
        let db_str = active_db_path.display().to_string();
        state.invalidate_db_caches(&db_str);
        if let Ok(mut ic) = state.inactive_db_cache.lock() {
            ic.remove(&active_db_path);
        }
    }

    if let Ok(mut st) = state.auto_import.status.lock() {
        st.last_scan_at = Some(finished_at);
        st.session_hands_inserted += total_inserted;
        st.session_hands_deduped += total_deduped;
        st.session_cards_merged += total_merged;
        st.session_files_processed += total_files;
        if total_inserted > 0 || total_merged > 0 {
            st.last_import_at = Some(finished_at);
            st.revision += 1;
        }
    }

    CycleSummary {
        ran: true,
        skipped_reason: None,
        hands_inserted: total_inserted,
        hands_deduped: total_deduped,
        cards_merged: total_merged,
        files_processed: total_files,
    }
}

fn commit_built_chunk_unless_shutting_down(
    db_arc: &std::sync::RwLock<pd_storage::Database>,
    built: pd_storage::BuiltChunkWork,
    shutdown_flag: &AtomicBool,
    job_cancel: &AtomicBool,
    state: &AppState,
    db_path: &Path,
) -> anyhow::Result<()> {
    if shutdown_flag.load(Ordering::Acquire) {
        built.discard();
        job_cancel.store(true, Ordering::Release);
        return Err(anyhow::anyhow!("auto-import shutting down"));
    }
    let (h_cnt, sig) = {
        let mut db = db_arc
            .write()
            .map_err(|_| anyhow::anyhow!("db lock poisoned"))?;
        if shutdown_flag.load(Ordering::Acquire) {
            built.discard();
            job_cancel.store(true, Ordering::Release);
            return Err(anyhow::anyhow!("auto-import shutting down"));
        }
        db.commit_prepared_chunk(built)?;
        (db.fast_live_hand_count(), db.db_snapshot_sig())
    };
    state.update_cached_db_meta(db_path, h_cnt, Some(sig));
    Ok(())
}

/// Spawn the lightweight background auto-import watcher task.
/// Runs with 0% CPU while disabled or idle; checks every `poll_interval_secs`.
pub fn spawn_auto_import_worker(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut secs_since_last = 0u64;
        loop {
            for _ in 0..8 {
                if state.auto_import.shutdown.load(Ordering::Acquire) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if state.auto_import.shutdown.load(Ordering::Acquire) {
                return;
            }
            secs_since_last = secs_since_last.saturating_add(2);
            let cfg = load_auto_import_config(&state);
            if !cfg.enabled || cfg.folders.is_empty() {
                secs_since_last = 0;
                continue;
            }
            let interval = cfg.poll_interval_secs.clamp(5, 300);
            if secs_since_last < interval {
                continue;
            }
            secs_since_last = 0;
            let state_cl = state.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = run_auto_import_cycle(&state_cl, false);
            })
            .await;
        }
    });
}

// ============================================================================
// HTTP Handlers
// ============================================================================

fn build_status_response(state: &AppState) -> AutoImportStatusResponse {
    let config = load_auto_import_config(state);
    let mut status = state
        .auto_import
        .status
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();
    status.scanning = state.auto_import.scanning.load(Ordering::SeqCst);
    let (active_db_path, active_db_uuid) = match state.active_db() {
        Ok((p, db_arc)) => {
            let uuid = db_arc
                .read()
                .map(|db| db.db_uuid().to_string())
                .unwrap_or_default();
            (
                Some(strip_windows_unc_prefix_str(&p.display().to_string())),
                uuid,
            )
        }
        Err(_) => (None, String::new()),
    };
    for f in &config.folders {
        let entry = status.folder_stats.entry(f.id.clone()).or_default();
        entry.exists = Path::new(f.path.trim()).is_dir();
        entry.refresh_notice(&active_db_uuid);
    }
    AutoImportStatusResponse {
        config,
        status,
        active_db_path,
    }
}

pub async fn get_auto_import_status(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<AutoImportStatusResponse>> {
    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || build_status_response(&state_cl))
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))?;
    Ok(Json(resp))
}

pub async fn update_auto_import_config(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpdateAutoImportConfigRequest>,
) -> ApiResult<Json<AutoImportStatusResponse>> {
    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<AutoImportStatusResponse> {
        let mut cfg = load_auto_import_config(&state_cl);
        if let Some(en) = req.enabled {
            cfg.enabled = en;
        }
        if let Some(secs) = req.poll_interval_secs {
            cfg.poll_interval_secs = secs.clamp(5, 300);
        }
        if let Some(mut folders) = req.folders {
            for f in &mut folders {
                f.path = strip_windows_unc_prefix_str(f.path.trim());
                f.label = f.label.trim().to_string();
                f.target_db_path = f
                    .target_db_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(strip_windows_unc_prefix_str);
                f.rename_hero_to = f
                    .rename_hero_to
                    .as_deref()
                    .map(sanitize_hero_rename_nick)
                    .filter(|s| !s.is_empty());
            }
            folders.retain(|f| !f.path.is_empty());
            cfg.folders = folders;
        }
        save_auto_import_config(&state_cl, &cfg)?;
        Ok(build_status_response(&state_cl))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(resp))
}

pub async fn upsert_watch_folder(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpsertWatchFolderRequest>,
) -> ApiResult<Json<AutoImportStatusResponse>> {
    let clean_path = strip_windows_unc_prefix_str(req.path.trim());
    if clean_path.is_empty() {
        return Err(ApiError::bad_request("watch folder path cannot be empty"));
    }
    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<AutoImportStatusResponse> {
        let mut cfg = load_auto_import_config(&state_cl);
        let rename_nick = req
            .rename_hero_to
            .as_deref()
            .map(sanitize_hero_rename_nick)
            .filter(|s| !s.is_empty());
        if let Some(ref nick) = rename_nick {
            if let Ok(mut gcfg) = state_cl.global_config.lock() {
                let _ = push_hero_nick_preset(&mut gcfg, nick);
            }
        }
        let target_db = req
            .target_db_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(strip_windows_unc_prefix_str);
        let label = req
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                Path::new(&clean_path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Folder")
                    .to_string()
            });

        let norm_new = norm_path_key(&clean_path);
        let existing_idx = if let Some(ref id) = req.id {
            cfg.folders.iter().position(|f| f.id == *id)
        } else {
            cfg.folders
                .iter()
                .position(|f| norm_path_key(&f.path) == norm_new)
        };

        if let Some(idx) = existing_idx {
            let f = &mut cfg.folders[idx];
            f.path = clean_path;
            f.label = label;
            f.enabled = req.enabled;
            f.target_db_path = target_db;
            f.store_raw_text = req.store_raw_text;
            f.rename_hero_to = rename_nick;
        } else {
            let seq = state_cl.auto_import.id_seq.fetch_add(1, Ordering::Relaxed);
            let id = format!("wf_{}_{}", now_unix_secs(), seq);
            cfg.folders.push(AutoImportFolderConfig {
                id,
                path: clean_path,
                label,
                enabled: req.enabled,
                target_db_path: target_db,
                store_raw_text: req.store_raw_text,
                rename_hero_to: rename_nick,
            });
            if req.auto_enable_master.unwrap_or(true) && req.enabled {
                cfg.enabled = true;
            }
        }
        save_auto_import_config(&state_cl, &cfg)?;
        Ok(build_status_response(&state_cl))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(resp))
}

pub async fn delete_watch_folder(
    State(state): State<Arc<AppState>>,
    AxumPath(folder_id): AxumPath<String>,
) -> ApiResult<Json<AutoImportStatusResponse>> {
    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<AutoImportStatusResponse> {
        let mut cfg = load_auto_import_config(&state_cl);
        cfg.folders.retain(|f| f.id != folder_id);
        save_auto_import_config(&state_cl, &cfg)?;
        let old_prefix = format!("{folder_id}|");
        let mid_needle = format!("|{folder_id}|");
        let scope_suffix = format!("|{folder_id}");
        ensure_seen_cache_loaded(&state_cl);
        if let Ok(mut guard) = state_cl.auto_import.seen_cache.lock() {
            if let Some(ref mut seen) = *guard {
                let prev = seen.len();
                seen.retain(|k, _| !k.starts_with(&old_prefix) && !k.contains(&mid_needle));
                if seen.len() != prev {
                    save_seen_map(&state_cl, seen);
                }
            }
        }
        if let Ok(mut raw_fast) = state_cl.auto_import.raw_seen_fast.lock() {
            raw_fast.retain(|scope, _| !scope.ends_with(&scope_suffix));
        }
        if let Ok(mut st) = state_cl.auto_import.status.lock() {
            st.folder_stats.remove(&folder_id);
        }
        Ok(build_status_response(&state_cl))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(resp))
}

pub async fn scan_auto_import_now(
    State(state): State<Arc<AppState>>,
    body: Option<Json<ScanNowRequest>>,
) -> ApiResult<Json<ScanNowResponse>> {
    let force_immediate = body.map(|Json(r)| r.force_immediate).unwrap_or(true);
    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ScanNowResponse {
        let summary = run_auto_import_cycle(&state_cl, force_immediate);
        let status = state_cl
            .auto_import
            .status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        ScanNowResponse {
            ran: summary.ran,
            skipped_reason: summary.skipped_reason,
            hands_inserted: summary.hands_inserted,
            hands_deduped: summary.hands_deduped,
            cards_merged: summary.cards_merged,
            files_processed: summary.files_processed,
            status,
        }
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))?;
    Ok(Json(resp))
}

/// Read-only auto-discovery of standard installed poker room & Hand2Note 3 hand-history folders.
pub async fn discover_room_folders(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<DiscoverRoomFoldersResponse>> {
    let state_cl = state.clone();
    let detected = tokio::task::spawn_blocking(move || -> Vec<DetectedRoomFolderDto> {
        let cfg = load_auto_import_config(&state_cl);
        let existing_keys: HashSet<String> =
            cfg.folders.iter().map(|f| norm_path_key(&f.path)).collect();
        let mut seen_out: HashSet<String> = HashSet::new();
        let mut out: Vec<DetectedRoomFolderDto> = Vec::new();

        let mut push_if_dir = |p: PathBuf, label: &str, room_hint: &str, hero_rename: bool| {
            if !p.is_dir() {
                return;
            }
            let display = strip_windows_unc_prefix_str(&p.display().to_string());
            let key = norm_path_key(&display);
            if !seen_out.insert(key.clone()) {
                return;
            }
            out.push(DetectedRoomFolderDto {
                path: display,
                label: label.to_string(),
                room_hint: room_hint.to_string(),
                already_added: existing_keys.contains(&key),
                suggests_hero_rename: hero_rename,
            });
        };

        let local_app = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let app_data = std::env::var_os("APPDATA").map(PathBuf::from);
        let user_prof = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from);

        // 1. Hand2Note 3 standard & configured archive / auto-import directories (strictly read-only!)
        let h2n_dir = state_cl.effective_h2n_config_dir();
        if let Some(parent) = h2n_dir.parent() {
            push_if_dir(parent.join("HandHistory"), "Hand2Note 3 HandHistory", "h2n3", false);
            push_if_dir(parent.join("Archive"), "Hand2Note 3 Archive", "h2n3", false);
        }
        push_if_dir(PathBuf::from(r"C:\Hand2Note\HandHistory"), "Hand2Note HandHistory", "h2n3", false);
        push_if_dir(PathBuf::from(r"C:\Hand2Note\Archive"), "Hand2Note Archive", "h2n3", false);
        if let Some(ref up) = user_prof {
            push_if_dir(up.join("Documents").join("Hand2Note").join("HandHistory"), "Hand2Note Documents", "h2n3", false);
            push_if_dir(up.join("Hand2Note").join("HandHistory"), "Hand2Note User", "h2n3", false);
        }

        // 2. PokerStars variants
        if let Some(ref la) = local_app {
            for variant in [
                "PokerStars",
                "PokerStars.EU",
                "PokerStars.ES",
                "PokerStars.UK",
                "PokerStars.FR",
                "PokerStars.IT",
                "PokerStars.NET",
            ] {
                push_if_dir(la.join(variant).join("HandHistory"), &format!("{variant} HandHistory"), "pokerstars", false);
            }
            // 888poker
            push_if_dir(la.join("888poker").join("HandHistory"), "888poker HandHistory", "888poker", false);
            // GGPoker / PokerOK / Natural8
            for gg in ["GGPoker", "PokerOK", "Natural8", "GGPokerUK"] {
                push_if_dir(la.join(gg).join("HandHistory"), &format!("{gg} HandHistory"), "ggpoker", true);
            }
            // CoinPoker
            push_if_dir(la.join("CoinPoker").join("HandHistory"), "CoinPoker HandHistory", "coinpoker", true);
            push_if_dir(la.join("CoinPoker"), "CoinPoker Data", "coinpoker", true);
            // WPN
            for wpn in ["AmericasCardroom", "PokerKing", "BlackChipPoker", "ACR Poker"] {
                push_if_dir(la.join(wpn).join("handHistory"), &format!("{wpn} HandHistory"), "wpn", false);
            }
            // iPoker / RedStar
            push_if_dir(la.join("RedStar Poker").join("data"), "RedStar Poker (iPoker)", "ipoker", false);
            push_if_dir(la.join("iPoker").join("HandHistory"), "iPoker HandHistory", "ipoker", false);
            // WPT Global
            push_if_dir(la.join("WPTGlobal").join("HandHistory"), "WPT Global HandHistory", "wpt", false);
        }

        if let Some(ref up) = user_prof {
            let docs = up.join("Documents");
            push_if_dir(docs.join("888poker").join("HandHistory"), "888poker (Documents)", "888poker", false);
            push_if_dir(docs.join("GGPoker").join("HandHistory"), "GGPoker (Documents)", "ggpoker", true);
            push_if_dir(docs.join("CoinPoker"), "CoinPoker (Documents)", "coinpoker", true);
            push_if_dir(docs.join("WPTGlobal"), "WPT Global (Documents)", "wpt", false);
            // Winamax accounts/*/history
            let wina = docs.join("Winamax Poker").join("accounts");
            if let Ok(rd) = std::fs::read_dir(&wina) {
                for ent in rd.flatten() {
                    let hist = ent.path().join("history");
                    if hist.is_dir() {
                        let acc = ent.file_name().to_string_lossy().to_string();
                        push_if_dir(hist, &format!("Winamax ({acc})"), "winamax", false);
                    }
                }
            }
        }

        if let Some(ref ad) = app_data {
            push_if_dir(ad.join("888poker").join("HandHistory"), "888poker (AppData)", "888poker", false);
            push_if_dir(ad.join("GGPoker").join("HandHistory"), "GGPoker (AppData)", "ggpoker", true);
        }

        // Standard C:\ WPN install locations
        for (p, lbl) in [
            (r"C:\AmericasCardroom\handHistory", "ACR Poker (WPN)"),
            (r"C:\PokerKing\handHistory", "PokerKing (WPN)"),
            (r"C:\BlackChipPoker\handHistory", "BlackChip Poker (WPN)"),
            (r"C:\WPN\handHistory", "WPN HandHistory"),
        ] {
            push_if_dir(PathBuf::from(p), lbl, "wpn", false);
        }

        out
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))?;

    Ok(Json(DiscoverRoomFoldersResponse { detected }))
}

#[cfg(test)]
mod tests_v5078 {
    use super::AutoImportObs;
    use crate::importer::ImportLiveObserver;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn v5078_k28_and_k07b_observer_separates_non_failure_warnings() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let job_cancel = Arc::new(AtomicBool::new(false));
        let obs = AutoImportObs::new(shutdown, job_cancel);
        obs.on_warning("summary.txt: no hands".into());
        obs.on_no_hands_recognised("summary.txt: no hands");
        obs.on_archive_entry_failed("Ошибка в записи архива bad.txt: damaged");
        let all = obs.take_warnings();
        assert_eq!(all.len(), 2);
        let no_hands = obs.take_no_hands_msg();
        let entry_failed = obs.take_entry_failed_msgs();
        let failures: Vec<_> = all
            .iter()
            .filter(|w| no_hands.as_ref() != Some(*w) && !entry_failed.contains(*w))
            .collect();
        assert!(failures.is_empty(), "neither summary-only nor partial-entry warning should block seen state");
    }

    #[test]
    fn p1_06_job_cancel_does_not_poison_shutdown_flag() {
        let dir = std::env::temp_dir().join(format!("pd_p1_06_ai_{}", std::process::id()));
        let watch_dir = dir.join("watch");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&watch_dir).unwrap();

        let cfg = crate::state::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state =
            crate::state::AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_path = dir.join("ai.pddb");
        let _ = state.open_or_create_db(&db_path, true, true).unwrap();

        // Save watch folder in global config + write corrupt archive old enough to pass 2s debounce
        {
            let mut g = state.global_config.lock().unwrap();
            let cfg_json = serde_json::json!({
                "enabled": true,
                "poll_interval_secs": 15,
                "folders": [{
                    "id": "r1",
                    "label": "W",
                    "path": watch_dir.display().to_string(),
                    "enabled": true,
                    "store_raw_text": false,
                    "target_db_path": null
                }]
            })
            .to_string();
            g.set_setting(pd_storage::SETTING_AUTO_IMPORT_CONFIG, &cfg_json)
                .unwrap();
        }
        let bad_zip = watch_dir.join("broken.zip");
        std::fs::write(&bad_zip, b"not-a-valid-zip-payload").unwrap();
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&bad_zip) {
            let _ = f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(10));
        }

        let summary1 = super::run_auto_import_cycle(&state, true);
        assert!(summary1.ran, "first cycle should run cleanly");
        assert!(
            !state.auto_import.shutdown.load(Ordering::Relaxed),
            "per-job error/cancel must NEVER poison server shutdown flag"
        );

        let summary2 = super::run_auto_import_cycle(&state, true);
        assert_ne!(
            summary2.skipped_reason.as_deref(),
            Some("server shutting down"),
            "subsequent cycle must not abort with server shutting down"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_idle_by_waits_for_active_worker_and_times_out_when_busy() {
        use std::time::{Duration, Instant};
        let rt = super::AutoImportRuntime::default();
        assert!(rt.wait_idle_by(Instant::now() + Duration::from_millis(10)));

        let guard = super::ActiveAutoImportGuard::enter(&rt);
        assert!(
            !rt.wait_idle_by(Instant::now() + Duration::from_millis(30)),
            "wait_idle_by must return false while worker guard is held past deadline"
        );
        drop(guard);
        assert!(
            rt.wait_idle_by(Instant::now() + Duration::from_millis(50)),
            "wait_idle_by must return true once active worker drops"
        );
    }

    #[test]
    fn auto_import_aborts_cleanly_when_shutdown_triggers_under_read_lock() {
        let dir = std::env::temp_dir().join(format!("pd_p1_01_ai_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = crate::state::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state =
            crate::state::AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_path = dir.join("p1_01.pddb");
        let (_, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

        let ps_hand = "\
PokerStars Hand #999000111: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 ET\n\
Table 'UnitTest' 2-max Seat #1 is the button\n\
Seat 1: Alpha ($100.00 in chips)\n\
Seat 2: Bravo ($100.00 in chips)\n\
Alpha: posts small blind $0.50\n\
Bravo: posts big blind $1.00\n\
*** HOLE CARDS ***\n\
Dealt to Alpha [As Kd]\n\
Alpha: folds\n\
Uncalled bet ($0.50) returned to Bravo\n\
Bravo collected $1.00 from pot\n\
*** SUMMARY ***\n\
Total pot $1.00 | Rake $0.00\n\
Seat 1: Alpha (button) (small blind) folded before Flop\n\
Seat 2: Bravo (big blind) collected ($1.00)\n";
        let (canonical, quarantined) =
            crate::importer::process_hand_chunk(vec![ps_hand.to_string()], true, 1);
        assert_eq!(canonical.len(), 1);
        assert!(quarantined.is_empty());

        let (upload_id, built) = {
            let mut db = db_arc.write().unwrap();
            let uid = db
                .begin_streaming_upload(
                    "p1_01.txt",
                    pd_storage::IngestOptions { store_raw_text: true },
                )
                .unwrap();
            let prep = db.prepare_upload_chunk(uid, canonical, quarantined).unwrap();
            drop(db);
            let built = prep.build_segment().unwrap();
            (uid, built)
        };

        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let job_cancel = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));

        let read_guard = db_arc.read().unwrap();
        let db_w = Arc::clone(&db_arc);
        let st_w = Arc::clone(&state);
        let p_w = db_path.clone();
        let sd_w = Arc::clone(&shutdown_flag);
        let jc_w = Arc::clone(&job_cancel);
        let ent_w = Arc::clone(&entered);
        let worker = std::thread::spawn(move || {
            ent_w.store(true, Ordering::Release);
            super::commit_built_chunk_unless_shutting_down(
                &db_w,
                built,
                &sd_w,
                &jc_w,
                &st_w,
                &p_w,
            )
        });
        while !entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
        shutdown_flag.store(true, Ordering::Release);
        drop(read_guard);

        let res = worker.join().unwrap();
        assert!(res.is_err(), "commit blocked behind read lock must abort once shutdown fires");
        assert!(job_cancel.load(Ordering::Acquire));

        {
            let mut db = db_arc.write().unwrap();
            let _ = db.cancel_streaming_upload(upload_id, false);
            assert_eq!(db.fast_live_hand_count(), 0);
            assert!(db.segments().is_empty());
        }
        let seg_count = std::fs::read_dir(db_path.join("segments"))
            .map(|rd| rd.count())
            .unwrap_or(0);
        assert_eq!(seg_count, 0, "discard() must clean uncommitted segment directory");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
