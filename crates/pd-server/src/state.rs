use crate::dto::{strip_nul, strip_windows_unc_prefix, strip_windows_unc_prefix_str};
use crate::error::{ApiError, ApiResult};
use crate::handlers_popups::EvaluatePopupResponse;
use crate::handlers_stats::{looks_like_h2n_stat_id, resolve_stat_id_in_registry, InspectStatResponse};
use crate::importer::ImportJobManager;
use pd_h2n::{compile_h2n_popup, CompiledPopupBundle, H2nConfigCatalog, ImportedPopup};
pub use pd_h2n::sanitize_imported_popup;
use pd_stats::{
    default_registry, portrait_cubes_pack, CachedPotHandIndex, PortraitCubesPack, SizingBucketDef,
    StatRegistry,
};
use pd_stats::pot_report::MttEntriesSummary;
use pd_storage::{
    Database, GlobalConfigStore, PopupRecord, SETTING_H2N_CONFIG_DIR,
    SETTING_SIZING_BUCKETS, SETTING_UI_LANGUAGE, SETTING_UI_THEME,
};
#[cfg(feature = "cloud")]
use pd_storage::{default_global_config_path, BulochkaCabinetStore};
#[cfg(not(feature = "cloud"))]
pub use pd_storage::default_offline_config_path;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

pub const DEFAULT_H2N_CONFIG_DIR: &str = r"C:\Program Files\Hand2Note\Config";
pub const SETTING_ANTIFRAUD_PROFILES_DIR: &str = "antifraud_profiles_dir";
pub const SETTING_LEGACY_ALIASES_MIGRATED_DBS: &str = "legacy_aliases_migrated_dbs_json";

/// User-editable sizing distribution bucket boundaries persisted in `GlobalConfigStore`
/// and included in portable `.pdpack.json` exports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SizingBucketsConfig {
    /// Postflop % of pot upper boundaries, e.g. `[25, 40, 60, 90, 110, 175]` ->
    /// `≤25%`, `25–40%`, `40–60%`, `60–90%`, `90–110%`, `110–175%`, `175%+`.
    pub postflop_pot_edges: Vec<i64>,
    /// Preflop / BB sizing upper boundaries, e.g. `[2.0, 2.5, 3.0, 4.0, 5.0, 7.0]` ->
    /// `≤2bb`, `2–2.5bb`, `2.5–3bb`, `3–4bb`, `4–5bb`, `5–7bb`, `7bb+`.
    pub preflop_bb_edges: Vec<f64>,
}

impl Default for SizingBucketsConfig {
    fn default() -> Self {
        Self {
            postflop_pot_edges: vec![25, 40, 60, 90, 110, 175],
            preflop_bb_edges: vec![2.0, 2.5, 3.0, 4.0, 5.0, 7.0],
        }
    }
}

fn fmt_bb_edge(v: f64) -> String {
    if (v - v.round()).abs() < 1e-6 {
        format!("{}", v.round() as i64)
    } else if (v * 10.0 - (v * 10.0).round()).abs() < 1e-6 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    }
}

impl SizingBucketsConfig {
    pub fn sanitized(&self) -> Self {
        let mut pot: Vec<i64> = self
            .postflop_pot_edges
            .iter()
            .copied()
            .filter(|&v| v > 0 && v <= 5000)
            .collect();
        pot.sort_unstable();
        pot.dedup();
        pot.truncate(16);
        if pot.is_empty() {
            pot = Self::default().postflop_pot_edges;
        }

        let mut bb: Vec<f64> = self
            .preflop_bb_edges
            .iter()
            .copied()
            .filter(|&v| v.is_finite() && v > 0.0 && v <= 500.0)
            .map(|v| (v * 100.0).round() / 100.0)
            .collect();
        bb.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        bb.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
        bb.truncate(16);
        if bb.is_empty() {
            bb = Self::default().preflop_bb_edges;
        }

        Self {
            postflop_pot_edges: pot,
            preflop_bb_edges: bb,
        }
    }

    pub fn to_postflop_buckets(&self) -> Vec<SizingBucketDef> {
        let clean = self.sanitized();
        let edges = &clean.postflop_pot_edges;
        let mut out = Vec::with_capacity(edges.len() + 1);
        // Half-open `[lo, hi)`: add +1 bp on upper edges so `≤25%` includes exact `25.00%` (`2500 bp`).
        out.push(SizingBucketDef::new(
            format!("≤{}%", edges[0]),
            0,
            Some(edges[0] * 100 + 1),
        ));
        for w in edges.windows(2) {
            out.push(SizingBucketDef::new(
                format!("{}–{}%", w[0], w[1]),
                w[0] * 100 + 1,
                Some(w[1] * 100 + 1),
            ));
        }
        let last = *edges.last().unwrap();
        out.push(SizingBucketDef::new(
            format!("{last}%+"),
            last * 100 + 1,
            None,
        ));
        out
    }

    pub fn to_preflop_bb_buckets(&self) -> Vec<SizingBucketDef> {
        let clean = self.sanitized();
        let edges = &clean.preflop_bb_edges;
        let mut out = Vec::with_capacity(edges.len() + 1);
        // Half-open `[lo, hi)`: add +1 bp on upper edges so `≤2bb` includes exact `2.00bb` min-opens (`20000 bp`).
        let first_bp = (edges[0] * 10_000.0).round() as i64;
        out.push(SizingBucketDef::new(
            format!("≤{}bb", fmt_bb_edge(edges[0])),
            0,
            Some(first_bp + 1),
        ));
        for w in edges.windows(2) {
            let lo = (w[0] * 10_000.0).round() as i64;
            let hi = (w[1] * 10_000.0).round() as i64;
            out.push(SizingBucketDef::new(
                format!("{}–{}bb", fmt_bb_edge(w[0]), fmt_bb_edge(w[1])),
                lo + 1,
                Some(hi + 1),
            ));
        }
        let last = *edges.last().unwrap();
        let last_bp = (last * 10_000.0).round() as i64;
        out.push(SizingBucketDef::new(
            format!("{}bb+", fmt_bb_edge(last)),
            last_bp + 1,
            None,
        ));
        out
    }
}

pub struct CachedPopup {
    pub popup_id: i64,
    pub updated_at: i64,
    pub name: String,
    pub source: String,
    pub popup: ImportedPopup,
    pub theme_json: String,
    pub compiled_h2n: Option<CompiledPopupBundle>,
    pub registry: StatRegistry,
}

pub const POPUP_CACHE_CAP: usize = 16;
pub const POPUP_META_CACHE_CAP: usize = 128;
pub const H2N_CACHE_CAP: usize = 4;
pub const INACTIVE_DB_CACHE_CAP: usize = 64;
pub const POPUP_EVAL_CACHE_CAP: usize = 128;
pub const INSPECT_STAT_CACHE_CAP: usize = 32;

/// RAII cancellation flag set on HTTP client disconnect (`Drop` sets the flag to `true`).
pub struct CancelOnDrop(pub Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Bounded LRU cache for evaluated popup pages (invalidated automatically via `db_snapshot_sig`,
/// `popup.updated_at`, subject membership JSON, and `invalidate_popup_caches()`).
#[derive(Default)]
pub struct PopupEvalCache {
    map: HashMap<String, EvaluatePopupResponse>,
    order: VecDeque<String>,
}

/// Bounded LRU cache for 1-click Cell Inspector results (`POST /api/stats/inspect`), keyed by
/// `(db_path, db_snapshot_sig, popup_ver, stat_id, subject, query_filter, hand_set, subfilters, sizing_cfg, limit, offset)`.
#[derive(Default)]
pub struct InspectStatCache {
    map: HashMap<String, InspectStatResponse>,
    order: VecDeque<String>,
}

impl InspectStatCache {
    pub fn get(&mut self, key: &str) -> Option<InspectStatResponse> {
        let val = self.map.get(key)?.clone();
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            if let Some(k) = self.order.remove(pos) {
                self.order.push_back(k);
            }
        }
        Some(val)
    }

    pub fn insert(&mut self, key: String, val: InspectStatResponse) {
        if self.map.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        } else if self.map.len() >= INSPECT_STAT_CACHE_CAP {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    pub fn invalidate_db(&mut self, db_path_str: &str) {
        let prefix = format!(
            "[{},",
            serde_json::to_string(db_path_str).unwrap_or_default()
        );
        let mut keep = VecDeque::with_capacity(self.order.len());
        while let Some(k) = self.order.pop_front() {
            let matches = {
                #[cfg(windows)]
                {
                    k.get(..prefix.len())
                        .is_some_and(|p| p.eq_ignore_ascii_case(&prefix))
                }
                #[cfg(not(windows))]
                {
                    k.starts_with(&prefix)
                }
            };
            if matches {
                self.map.remove(&k);
            } else {
                keep.push_back(k);
            }
        }
        self.order = keep;
    }
}

impl PopupEvalCache {
    pub fn get(&mut self, key: &str) -> Option<EvaluatePopupResponse> {
        let val = self.map.get(key)?.clone();
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            if let Some(k) = self.order.remove(pos) {
                self.order.push_back(k);
            }
        }
        Some(val)
    }

    pub fn insert(&mut self, key: String, val: EvaluatePopupResponse) {
        if self.map.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        } else if self.map.len() >= POPUP_EVAL_CACHE_CAP {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn invalidate_db(&mut self, db_path_str: &str) {
        let prefix = format!(
            "[{},",
            serde_json::to_string(db_path_str).unwrap_or_default()
        );
        let mut keep = VecDeque::with_capacity(self.order.len());
        while let Some(k) = self.order.pop_front() {
            let matches = {
                #[cfg(windows)]
                {
                    k.get(..prefix.len())
                        .is_some_and(|p| p.eq_ignore_ascii_case(&prefix))
                }
                #[cfg(not(windows))]
                {
                    k.starts_with(&prefix)
                }
            };
            if matches {
                self.map.remove(&k);
            } else {
                keep.push_back(k);
            }
        }
        self.order = keep;
    }
}

/// Bounded generic LRU cache keyed by serialized JSON arrays starting with `[db_path_str, ...]`.
pub struct LruDbCache<V> {
    cap: usize,
    map: HashMap<String, V>,
    order: VecDeque<String>,
}

impl<V: Clone> LruDbCache<V> {
    pub fn with_cap(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn get(&mut self, key: &str) -> Option<V> {
        let val = self.map.get(key)?.clone();
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            if let Some(k) = self.order.remove(pos) {
                self.order.push_back(k);
            }
        }
        Some(val)
    }

    pub fn insert(&mut self, key: String, val: V) {
        if self.map.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        } else if self.map.len() >= self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    pub fn invalidate_db(&mut self, db_path_str: &str) {
        let prefix = format!(
            "[{},",
            serde_json::to_string(db_path_str).unwrap_or_default()
        );
        let mut keep = VecDeque::with_capacity(self.order.len());
        while let Some(k) = self.order.pop_front() {
            let matches = {
                #[cfg(windows)]
                {
                    k.get(..prefix.len())
                        .is_some_and(|p| p.eq_ignore_ascii_case(&prefix))
                }
                #[cfg(not(windows))]
                {
                    k.starts_with(&prefix)
                }
            };
            if matches {
                self.map.remove(&k);
            } else {
                keep.push_back(k);
            }
        }
        self.order = keep;
    }
}

#[derive(Clone, Debug)]
pub struct CachedPopupListMeta {
    pub popup_id: i64,
    pub name: String,
    pub source: String,
    pub page_count: usize,
    pub is_hud: bool,
    pub was_encrypted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Configuration for launching the local Hand2Note 5 Axum HTTP/WS server.
///
/// NOTE: Keeps exact 6-field layout for 100% compatibility with `pd-desktop`.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    /// Optional `.pddb` directory opened (or created) on startup as the initial active database.
    pub initial_db: Option<PathBuf>,
    /// Directory containing built SPA assets (`ui/dist/`). Auto-discovered if `None`.
    pub ui_dist_dir: Option<PathBuf>,
    /// Default Hand2Note 3 Config folder path for 1-click scan/import.
    pub default_h2n_config: PathBuf,
    /// Optional path to `pokerdesk.dll` passed to Python research scripts via `POKERDESK_DLL`.
    pub dll_path: Option<PathBuf>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8787,
            initial_db: None,
            ui_dist_dir: None,
            default_h2n_config: PathBuf::from(DEFAULT_H2N_CONFIG_DIR),
            dll_path: None,
        }
    }
}

/// Canonicalizes/absolutizes a `config.sqlite` (or config dir) path and strips any Windows
/// `\\?\` verbatim UNC prefix so child processes (`HAND2NOTE5_CONFIG_DIR`) never depend on
/// relative working directories even after `os.chdir(...)`.
pub fn absolutize_config_path(p: PathBuf) -> PathBuf {
    let abs = if p.is_absolute() {
        p
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(&p)
    } else {
        p
    };
    if let Ok(canon) = std::fs::canonicalize(&abs) {
        return strip_windows_unc_prefix(&canon);
    }
    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            return strip_windows_unc_prefix(&canon_parent.join(name));
        }
    }
    strip_windows_unc_prefix(&abs)
}

impl ServerConfig {
    /// Resolves the shared `config.sqlite` path (`HAND2NOTE5_CONFIG_DIR` / `POKERDESK_CONFIG_DIR`
    /// env override, otherwise `%LOCALAPPDATA%\Hand2Note 5\config.sqlite`).
    pub fn resolve_config_path(&self) -> PathBuf {
        for var in ["HAND2NOTE5_CONFIG_DIR", "POKERDESK_CONFIG_DIR"] {
            if let Ok(val) = std::env::var(var) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    let p = PathBuf::from(trimmed);
                    let resolved = if p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("sqlite") || e.eq_ignore_ascii_case("db"))
                    {
                        p
                    } else {
                        p.join("config.sqlite")
                    };
                    return absolutize_config_path(resolved);
                }
            }
        }
        #[cfg(feature = "cloud")]
        {
            absolutize_config_path(default_global_config_path())
        }
        #[cfg(not(feature = "cloud"))]
        {
            absolutize_config_path(default_offline_config_path())
        }
    }
}

pub struct DbManager {
    pub active_path: Option<PathBuf>,
    pub databases: BTreeMap<PathBuf, Arc<RwLock<Database>>>,
}

impl DbManager {
    pub fn new() -> Self {
        Self {
            active_path: None,
            databases: BTreeMap::new(),
        }
    }
}

impl Default for DbManager {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII guard enforcing at most one active import per database path.
pub struct ActiveImportGuard {
    set: Arc<Mutex<HashSet<PathBuf>>>,
    path: PathBuf,
    idle_cv: Option<Arc<Condvar>>,
}

#[cfg(test)]
impl ActiveImportGuard {
    pub(crate) fn new(set: Arc<Mutex<HashSet<PathBuf>>>, path: PathBuf) -> Self {
        Self {
            set,
            path,
            idle_cv: None,
        }
    }
}

impl Drop for ActiveImportGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.set.lock() {
            g.remove(&self.path);
            if g.is_empty() {
                if let Some(ref cv) = self.idle_cv {
                    cv.notify_all();
                }
            }
        }
    }
}

/// Specification for opening a detached floating native Hand Details window in `pd-desktop`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenHandWindowRequest {
    pub url_query: String,
    pub title: String,
    pub mode: String,
    pub width: u32,
    pub height: u32,
    pub min_width: u32,
    pub min_height: u32,
}

/// Optional native desktop window host wired in by `pd-desktop` (None in standalone HTTP server mode).
pub trait DesktopWindowHost: Send + Sync {
    fn open_hand_window(&self, req: OpenHandWindowRequest) -> Result<u64, String>;
    fn set_window_always_on_top(&self, window_id: u64, on_top: bool) -> Result<(), String>;
    fn resize_window(
        &self,
        window_id: u64,
        width: u32,
        height: u32,
        mode: Option<String>,
        auto_fit: bool,
    ) -> Result<(), String>;
    fn get_main_zoom(&self) -> f64 {
        1.0
    }
    fn set_main_zoom(&self, zoom: f64) -> Result<f64, String> {
        Ok(zoom)
    }
    /// Requests the desktop host to gracefully close after an in-app update installer launches.
    fn request_graceful_exit(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Live progress & error state for an asynchronous background `.pddb` open (e.g. 270M-hand DBs on startup).
#[derive(Clone, Debug)]
pub struct OpeningDbStatus {
    pub path: PathBuf,
    pub progress: Arc<pd_storage::DbOpenProgress>,
    pub error: Option<String>,
}

pub struct AppState {
    pub config: ServerConfig,
    pub config_path: PathBuf,
    pub started_at: Instant,
    pub db_mgr: RwLock<DbManager>,
    pub global_config: Mutex<GlobalConfigStore>,
    pub import_jobs: ImportJobManager,
    pub compact_jobs: CompactJobManager,
    pub export_jobs: ExportJobManager,
    /// Active import lockout set keyed by canonical DB path (`409 Conflict` on duplicate import).
    pub active_import_dbs: Arc<Mutex<HashSet<PathBuf>>>,
    /// Notified whenever `active_import_dbs` transitions back to empty on guard drop.
    pub active_db_writers_idle_cv: Arc<Condvar>,
    /// Server-wide cooperative shutdown flag checked by manual/auto DB writers and background jobs.
    pub shutting_down: Arc<AtomicBool>,
    /// Per-DB lockout preventing concurrent Bulochka.gg Vychitka uploads (double-click double-charge guard).
    #[cfg(feature = "cloud")]
    pub active_bulochka_uploads: Mutex<HashSet<PathBuf>>,
    /// Per-study-set cancellation flags for paced `study_all` /evaluate runners.
    #[cfg(feature = "cloud")]
    pub active_study_cancels:
        Mutex<std::collections::HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    /// Live background database open status surfaced via `GET /api/health`.
    pub opening_db: Mutex<Option<OpeningDbStatus>>,
    /// JoinHandle for the active background `h2n5-db-open` thread (bounded join on shutdown).
    pub opening_db_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Active DB-deletion lockout set keyed by canonical DB path (blocks concurrent open/activate/import).
    pub deleting_dbs: Arc<Mutex<HashSet<PathBuf>>>,
    /// Active DB-open paths set (blocks concurrent `delete_database` across TOCTOU window).
    pub opening_db_paths: Arc<Mutex<HashSet<PathBuf>>>,
    /// Last observed live hand count per DB path so `/api/health` never reports fake `0` on write-lock hit.
    pub cached_db_hands: Mutex<HashMap<PathBuf, u64>>,
    /// Lock-free cached DB snapshot signatures per DB path so `PopupEvalCache` hits never stall on `db_arc.read()`.
    pub cached_db_sigs: RwLock<HashMap<PathBuf, String>>,
    pub default_registry: Arc<StatRegistry>,
    pub portrait_pack: Arc<PortraitCubesPack>,
    pub h2n_cache: Mutex<HashMap<PathBuf, Arc<H2nConfigCatalog>>>,
    pub popup_cache: Mutex<HashMap<(i64, i64), Arc<CachedPopup>>>,
    pub popup_meta_cache: Mutex<HashMap<(i64, i64), CachedPopupListMeta>>,
    /// Cached H2N owner popup lookup (`lowercase h2n stat_id -> Some(popup_id)` or `None`), cleared in `invalidate_popup_caches()`.
    pub h2n_stat_owner_cache: Mutex<HashMap<String, Option<i64>>>,
    /// Lightweight per-popup search catalog `(updated_at, items)` so global search never thrashes `popup_cache`.
    pub popup_search_stats_cache:
        Mutex<HashMap<i64, (i64, Arc<Vec<crate::handlers_popups::CachedPopupSearchItem>>)>>,
    pub popup_eval_cache: Mutex<PopupEvalCache>,
    pub popup_events: pd_storage::segment::PlayerEventCache,
    pub inspect_stat_cache: Mutex<InspectStatCache>,
    pub pots_report_index_cache: Mutex<LruDbCache<Arc<CachedPotHandIndex>>>,
    pub mtt_entries_cache: Mutex<LruDbCache<Option<MttEntriesSummary>>>,
    pub quick_stats_game_cache:
        Mutex<HashMap<(String, u64, u8), crate::handlers_players::ReplayerQuickStats>>,
    /// Monotonic epoch bumped by `invalidate_popup_caches()` so stale background evaluations cannot repopulate caches.
    pub cache_epoch: AtomicU64,
    /// Monotonic epoch bumped atomically under `db_mgr.write()` whenever active DB switches.
    pub active_db_epoch: AtomicU64,
    /// Bounded semaphore capping concurrent heavy `.pddb` scans (prevents 38-thread pool thrash).
    pub heavy_query_sem: Arc<tokio::sync::Semaphore>,
    /// Per-(db, popup, client_scope) monotonic generation counters for cooperative cancellation of superseded popup evaluations.
    pub popup_eval_gens: Mutex<HashMap<(String, i64, String), Arc<AtomicU64>>>,
    /// Per-(db, client_scope) monotonic generation counters for cooperative cancellation of superseded Pots Report scans.
    pub pots_report_gens: Mutex<HashMap<(String, String), Arc<AtomicU64>>>,
    /// Cached summary DTOs for inactive saved databases (`recent_dbs`) keyed by canonical path
    /// and `(manifest_stamp, meta_stamp)` so `GET /api/databases` is < 1ms with ZERO file locks.
    pub inactive_db_cache: Mutex<HashMap<PathBuf, (u64, crate::handlers_db::DatabaseInfoDto)>>,
    /// Canonical paths of inactive `.pddb` databases currently queued or refreshing summaries in background.
    pub inactive_db_refreshing: Arc<Mutex<HashSet<PathBuf>>>,
    /// FIFO queue of canonical paths waiting for the single `h2n5-db-meta` worker.
    pub inactive_db_refresh_queue: Mutex<VecDeque<PathBuf>>,
    /// Canonical path currently being inspected inside `h2n5-db-meta`.
    pub inactive_db_refresh_current: Mutex<Option<PathBuf>>,
    /// Cooperative shutdown flag for `h2n5-db-meta`.
    pub inactive_db_refresh_cancel: Arc<AtomicBool>,
    /// True while a single `h2n5-db-meta` worker thread is live/draining the queue.
    pub inactive_db_refresh_worker_running: AtomicBool,
    /// Negative cache `(stamp, failed_at)` for inactive DBs whose lightweight summary failed.
    pub inactive_db_failed: Mutex<HashMap<PathBuf, (u64, Instant)>>,
    /// JoinHandle for the active background `h2n5-db-meta` thread.
    pub inactive_db_refresh_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Optional native desktop window host for spawning detached floating OS windows.
    pub window_host: RwLock<Option<Arc<dyn DesktopWindowHost>>>,
    /// Shared rustls HTTP client for optional user-initiated Bulochka.gg API requests.
    #[cfg(feature = "cloud")]
    pub bulochka_http: reqwest::Client,
    /// Cached latest account summary from `bulochka.gg` (`hands_left`, `credits_balance`, `limits`).
    #[cfg(feature = "cloud")]
    pub bulochka_account_cache: Mutex<Option<crate::handlers_bulochka::BulochkaAccountDto>>,
    /// Timestamp of the last live `fetch_remote_account` fill so idle sessions auto-refresh after TTL.
    #[cfg(feature = "cloud")]
    pub bulochka_account_cached_at: Mutex<Option<Instant>>,
    /// Global database-independent Bulochka Vychitka cabinet store (`bulochka_cabinet.sqlite`).
    #[cfg(feature = "cloud")]
    pub bulochka_cabinet: Mutex<BulochkaCabinetStore>,
    /// One-time guard ensuring known `.pddb` DBs' legacy study sets & `/evaluate` cache migrated globally.
    #[cfg(feature = "cloud")]
    pub legacy_study_dbs_migrated: AtomicBool,
    /// Blocking mutex serializing one-time legacy study sets migration so concurrent callers wait until it finishes.
    #[cfg(feature = "cloud")]
    pub legacy_study_migrate_mu: Mutex<()>,
    /// Normalized `db_key`s whose `bulochka_hand_asks` have been verified/migrated to `bulochka_cabinet`.
    #[cfg(feature = "cloud")]
    pub legacy_ask_migrated_keys: Mutex<HashSet<String>>,
    /// Blocking mutex serializing per-DB `bulochka_hand_asks` migration.
    #[cfg(feature = "cloud")]
    pub legacy_ask_migrate_mu: Mutex<()>,
    /// Single-flight guard for silent background `bulochka.gg` `raw_text` backfill.
    #[cfg(feature = "cloud")]
    pub bulochka_backfill_running: AtomicBool,
    /// Background auto-import watch-folders runtime status & scan lock.
    pub auto_import: Arc<crate::handlers_auto_import::AutoImportRuntime>,
    /// Verified signed updates cache (`GET/POST /api/updates/*`).
    #[cfg(feature = "cloud")]
    pub updater: Mutex<crate::updater::UpdaterState>,
    /// Single-flight guard preventing concurrent `launch_installer` invocations.
    #[cfg(feature = "cloud")]
    pub update_launch_in_progress: AtomicBool,
    /// Last observed SQLite `PRAGMA data_version` on `global_config` (detects external writes from `pokerdesk.dll`).
    pub last_config_data_version: AtomicI64,
    /// Optional per-session bearer token required on `/api/*` (`None` in unit tests/CLI unless configured).
    pub api_token: RwLock<Option<String>>,
    /// Bound local HTTP port used for strict `Host` validation (`0` = any port).
    pub bound_port: AtomicU16,
}

/// Strictly parse and validate a persisted alias `members_json` array.
/// Rejects malformed JSON, non-arrays, unsupported member item types, invalid field types,
/// and member objects missing both `player_id` and a non-empty `name`/`player_name`.
pub(crate) fn parse_alias_members_array(
    alias_name: &str,
    members_json: &str,
) -> ApiResult<Vec<serde_json::Value>> {
    pd_storage::parse_alias_members_array(alias_name, members_json)
        .map_err(|e| ApiError::internal(e.to_string()))
}

impl AppState {
    pub fn new(config: ServerConfig) -> anyhow::Result<Arc<Self>> {
        let cfg_path = config.resolve_config_path();
        Self::new_with_config_path(config, cfg_path)
    }

    pub fn new_with_config_path(
        config: ServerConfig,
        config_path: PathBuf,
    ) -> anyhow::Result<Arc<Self>> {
        // Best-effort cleanup of stale temp extraction dirs from prior crashed sessions (>1 hour old).
        crate::importer::cleanup_orphaned_extract_temps();
        let config_path = absolutize_config_path(config_path);
        let store = GlobalConfigStore::open_or_create(&config_path)?;
        let config_path = absolutize_config_path(config_path);
        #[cfg(feature = "cloud")]
        let cabinet_store = BulochkaCabinetStore::open_or_create(
            config_path.with_file_name("bulochka_cabinet.sqlite"),
        )?;
        let initial_config_data_version = store.data_version().unwrap_or(1);
        {
            let mut dirs: Vec<PathBuf> = Vec::new();
            let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
            if let Some(ref init_p) = config.initial_db {
                if let Some(par) = init_p.parent() {
                    if seen_dirs.insert(par.to_path_buf()) {
                        dirs.push(par.to_path_buf());
                    }
                }
            }
            if let Ok(parents) = store.get_recent_dbs() {
                for p in parents {
                    if let Some(par) = PathBuf::from(&p).parent() {
                        if seen_dirs.insert(par.to_path_buf()) {
                            dirs.push(par.to_path_buf());
                        }
                    }
                }
            }
            if !dirs.is_empty() {
                let _ = std::thread::Builder::new()
                    .name("pd-orphan-del-clean".into())
                    .spawn(move || cleanup_orphaned_deleting_dirs(&dirs));
            }
        }
        let state = Arc::new(Self {
            config: config.clone(),
            config_path,
            started_at: Instant::now(),
            db_mgr: RwLock::new(DbManager::new()),
            global_config: Mutex::new(store),
            import_jobs: ImportJobManager::new(),
            compact_jobs: CompactJobManager::new(),
            export_jobs: ExportJobManager::new(),
            active_import_dbs: Arc::new(Mutex::new(HashSet::new())),
            active_db_writers_idle_cv: Arc::new(Condvar::new()),
            shutting_down: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "cloud")]
            active_bulochka_uploads: Mutex::new(HashSet::new()),
            #[cfg(feature = "cloud")]
            active_study_cancels: Mutex::new(std::collections::HashMap::new()),
            opening_db: Mutex::new(None),
            opening_db_thread: Mutex::new(None),
            deleting_dbs: Arc::new(Mutex::new(HashSet::new())),
            opening_db_paths: Arc::new(Mutex::new(HashSet::new())),
            cached_db_hands: Mutex::new(HashMap::new()),
            cached_db_sigs: RwLock::new(HashMap::new()),
            default_registry: Arc::new(default_registry()),
            portrait_pack: Arc::new(portrait_cubes_pack()),
            h2n_cache: Mutex::new(HashMap::new()),
            popup_cache: Mutex::new(HashMap::new()),
            popup_meta_cache: Mutex::new(HashMap::new()),
            h2n_stat_owner_cache: Mutex::new(HashMap::new()),
            popup_search_stats_cache: Mutex::new(HashMap::new()),
            popup_eval_cache: Mutex::new(PopupEvalCache::default()),
            popup_events: Default::default(),
            inspect_stat_cache: Mutex::new(InspectStatCache::default()),
            pots_report_index_cache: Mutex::new(LruDbCache::with_cap(2)),
            mtt_entries_cache: Mutex::new(LruDbCache::with_cap(16)),
            quick_stats_game_cache: Mutex::new(HashMap::new()),
            cache_epoch: AtomicU64::new(0),
            active_db_epoch: AtomicU64::new(0),
            heavy_query_sem: Arc::new(tokio::sync::Semaphore::new(
                std::env::var("POKERDESK_MAX_CONCURRENT_SCANS")
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(2)
                    .clamp(1, 4),
            )),
            popup_eval_gens: Mutex::new(HashMap::new()),
            pots_report_gens: Mutex::new(HashMap::new()),
            inactive_db_cache: Mutex::new(HashMap::new()),
            inactive_db_refreshing: Arc::new(Mutex::new(HashSet::new())),
            inactive_db_refresh_queue: Mutex::new(VecDeque::new()),
            inactive_db_refresh_current: Mutex::new(None),
            inactive_db_refresh_cancel: Arc::new(AtomicBool::new(false)),
            inactive_db_refresh_worker_running: AtomicBool::new(false),
            inactive_db_failed: Mutex::new(HashMap::new()),
            inactive_db_refresh_thread: Mutex::new(None),
            window_host: RwLock::new(None),
            #[cfg(feature = "cloud")]
            bulochka_http: reqwest::Client::builder()
                .user_agent(concat!("Bulochka-h5/", env!("H2N5_APP_VERSION")))
                .timeout(Duration::from_secs(90))
                .connect_timeout(Duration::from_secs(12))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            #[cfg(feature = "cloud")]
            bulochka_account_cache: Mutex::new(None),
            #[cfg(feature = "cloud")]
            bulochka_account_cached_at: Mutex::new(None),
            #[cfg(feature = "cloud")]
            bulochka_cabinet: Mutex::new(cabinet_store),
            #[cfg(feature = "cloud")]
            legacy_study_dbs_migrated: AtomicBool::new(false),
            #[cfg(feature = "cloud")]
            legacy_study_migrate_mu: Mutex::new(()),
            #[cfg(feature = "cloud")]
            legacy_ask_migrated_keys: Mutex::new(HashSet::new()),
            #[cfg(feature = "cloud")]
            legacy_ask_migrate_mu: Mutex::new(()),
            #[cfg(feature = "cloud")]
            bulochka_backfill_running: AtomicBool::new(false),
            auto_import: Arc::new(crate::handlers_auto_import::AutoImportRuntime::default()),
            #[cfg(feature = "cloud")]
            updater: Mutex::new(crate::updater::UpdaterState::default()),
            #[cfg(feature = "cloud")]
            update_launch_in_progress: AtomicBool::new(false),
            last_config_data_version: AtomicI64::new(initial_config_data_version),
            api_token: RwLock::new(None),
            bound_port: AtomicU16::new(0),
        });

        if let Some(ref db_path) = config.initial_db {
            state
                .open_or_create_db(db_path, true, true)
                .map_err(|e| {
                    anyhow::anyhow!(
                        "failed to open initial db {}: {}",
                        db_path.display(),
                        e.message
                    )
                })?;
        }

        #[cfg(feature = "cloud")]
        {
            let state_bg = Arc::clone(&state);
            let _ = std::thread::Builder::new()
                .name("pd-study-migrate".into())
                .spawn(move || {
                    crate::handlers_bulochka::ensure_all_known_study_dbs_migrated(&state_bg);
                });
        }

        Ok(state)
    }

    /// Registers the native desktop multi-window host (called by `pd-desktop` on startup).
    pub fn set_window_host(&self, host: Arc<dyn DesktopWindowHost>) {
        if let Ok(mut g) = self.window_host.write() {
            *g = Some(host);
        }
    }

    pub fn window_host(&self) -> Option<Arc<dyn DesktopWindowHost>> {
        self.window_host.read().ok().and_then(|g| g.clone())
    }

    pub fn set_api_token(&self, token: Option<String>) {
        let normalized = token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        if let Ok(mut g) = self.api_token.write() {
            *g = normalized;
        }
    }

    pub fn api_token(&self) -> Option<String> {
        self.api_token.read().ok().and_then(|g| g.clone())
    }

    pub fn set_bound_port(&self, port: u16) {
        self.bound_port.store(port, Ordering::Release);
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port.load(Ordering::Acquire)
    }

    /// Bumps and returns the default per-popup evaluation generation counter + assigned ticket.
    pub fn next_popup_eval_gen(&self, popup_id: i64) -> (Arc<AtomicU64>, u64) {
        self.next_popup_eval_gen_scoped("", popup_id, "default")
    }

    /// Bumps and returns a `(db_key, popup_id, client_scope)` evaluation generation counter + ticket.
    pub fn next_popup_eval_gen_scoped(
        &self,
        db_key: &str,
        popup_id: i64,
        client_scope: &str,
    ) -> (Arc<AtomicU64>, u64) {
        let counter = if let Ok(mut map) = self.popup_eval_gens.lock() {
            if map.len() > 2048 {
                map.clear();
            }
            Arc::clone(
                map.entry((db_key.to_string(), popup_id, client_scope.to_string()))
                    .or_insert_with(|| Arc::new(AtomicU64::new(0))),
            )
        } else {
            Arc::new(AtomicU64::new(0))
        };
        let ticket = counter.fetch_add(1, Ordering::AcqRel) + 1;
        (counter, ticket)
    }

    /// Bumps and returns a `(db_key, client_scope)` Pots Report evaluation generation counter + ticket.
    pub fn next_pots_report_gen_scoped(
        &self,
        db_key: &str,
        client_scope: &str,
    ) -> (Arc<AtomicU64>, u64) {
        let counter = if let Ok(mut map) = self.pots_report_gens.lock() {
            if map.len() > 1024 {
                map.clear();
            }
            Arc::clone(
                map.entry((db_key.to_string(), client_scope.to_string()))
                    .or_insert_with(|| Arc::new(AtomicU64::new(0))),
            )
        } else {
            Arc::new(AtomicU64::new(0))
        };
        let ticket = counter.fetch_add(1, Ordering::AcqRel) + 1;
        (counter, ticket)
    }

    /// Evicts idle inactive `.pddb` handles if `db_path` is no longer the active DB.
    /// Must only be called AFTER the caller has dropped its `Arc<RwLock<Database>>`.
    pub fn evict_if_inactive(&self, db_path: &Path) {
        let active_other = self.db_mgr.read().ok().and_then(|mgr| {
            mgr.active_path
                .as_ref()
                .filter(|a| !Self::same_db_path(a, db_path))
                .cloned()
        });
        if let Some(keep_active) = active_other {
            self.evict_idle_inactive_dbs(&keep_active);
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutting_down)
    }

    /// Blocks until `active_import_dbs` drains or `deadline` expires.
    pub fn wait_active_db_writers_idle_by(&self, deadline: Instant) -> bool {
        let mut g = self
            .active_import_dbs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while !g.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let wait_dur = deadline.saturating_duration_since(now);
            let (guard, timeout_res) = self
                .active_db_writers_idle_cv
                .wait_timeout(g, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            g = guard;
            if !g.is_empty() && timeout_res.timed_out() {
                return false;
            }
        }
        true
    }

    /// Acquire exclusive import lock for `db_path`, returning `409 Conflict` if shutting down,
    /// deleting, or an import/compaction is already active.
    pub fn try_acquire_import_lock(&self, db_path: &Path) -> ApiResult<ActiveImportGuard> {
        if self.is_shutting_down() {
            return Err(ApiError::conflict(
                "Приложение завершает работу — новая запись в базу отменена.",
            ));
        }
        let norm = Self::normalize_db_path(db_path);
        // Lock ordering: `deleting_dbs` -> `active_import_dbs`.
        let del = self
            .deleting_dbs
            .lock()
            .map_err(|_| ApiError::internal("delete lock poisoned"))?;
        if del.iter().any(|p| Self::same_db_path(p, &norm)) {
            return Err(ApiError::conflict(
                "База данных сейчас удаляется — дождитесь завершения операции.",
            ));
        }
        let mut g = self
            .active_import_dbs
            .lock()
            .map_err(|_| ApiError::internal("import lock poisoned"))?;
        if self.is_shutting_down() {
            return Err(ApiError::conflict(
                "Приложение завершает работу — новая запись в базу отменена.",
            ));
        }
        if !g.insert(norm.clone()) {
            return Err(ApiError::conflict(
                "По этой базе уже выполняется импорт или компакция. Дождитесь завершения или нажмите «Остановить».",
            ));
        }
        Ok(ActiveImportGuard {
            set: Arc::clone(&self.active_import_dbs),
            path: norm,
            idle_cv: Some(Arc::clone(&self.active_db_writers_idle_cv)),
        })
    }

    pub(crate) fn same_db_path(a: &Path, b: &Path) -> bool {
        let a_str = strip_windows_unc_prefix_str(&a.display().to_string());
        let b_str = strip_windows_unc_prefix_str(&b.display().to_string());
        #[cfg(windows)]
        {
            a_str.eq_ignore_ascii_case(&b_str)
        }
        #[cfg(not(windows))]
        {
            a_str == b_str
        }
    }

    fn is_db_deleting(&self, norm: &Path) -> bool {
        self.deleting_dbs
            .lock()
            .ok()
            .is_some_and(|g| g.iter().any(|p| Self::same_db_path(p, norm)))
    }

    pub fn is_db_deleting_public(&self, path: &Path) -> bool {
        let norm = Self::normalize_db_path(path);
        self.is_db_deleting(&norm)
    }

    pub fn is_inactive_db_refresh_active(&self) -> bool {
        self.inactive_db_refresh_worker_running
            .load(Ordering::Acquire)
            || self
                .inactive_db_refreshing
                .lock()
                .ok()
                .is_some_and(|g| !g.is_empty())
    }

    pub fn is_inactive_db_failed_cached(&self, path: &Path, stamp: u64) -> bool {
        let norm = Self::normalize_db_path(path);
        if let Ok(mut map) = self.inactive_db_failed.lock() {
            if let Some(&(st, at)) = map.get(&norm) {
                if st == stamp && at.elapsed() < Duration::from_secs(120) {
                    return true;
                }
                map.remove(&norm);
            }
        }
        false
    }

    pub fn record_inactive_db_failed(&self, path: &Path, stamp: u64) {
        let norm = Self::normalize_db_path(path);
        if let Ok(mut map) = self.inactive_db_failed.lock() {
            map.insert(norm, (stamp, Instant::now()));
        }
    }

    pub fn clear_inactive_db_failed(&self, path: &Path) {
        let norm = Self::normalize_db_path(path);
        if let Ok(mut map) = self.inactive_db_failed.lock() {
            map.retain(|k, _| !Self::same_db_path(k, &norm));
        }
    }

    pub(crate) fn is_db_already_open(&self, path: &Path) -> bool {
        let norm = Self::normalize_db_path(path);
        self.db_mgr
            .read()
            .ok()
            .is_some_and(|mgr| mgr.databases.keys().any(|k| Self::same_db_path(k, &norm)))
    }

    pub fn update_cached_db_meta(&self, db_path: &Path, hands: u64, sig: Option<String>) {
        let norm = Self::normalize_db_path(db_path);
        if let Ok(mut m) = self.cached_db_hands.lock() {
            m.insert(norm.clone(), hands);
        }
        if let Some(s) = sig {
            if let Ok(mut m) = self.cached_db_sigs.write() {
                m.insert(norm, s);
            }
        }
    }

    pub fn get_cached_db_hands(&self, db_path: &Path) -> u64 {
        let norm = Self::normalize_db_path(db_path);
        self.cached_db_hands
            .lock()
            .ok()
            .and_then(|m| m.get(&norm).copied())
            .unwrap_or(0)
    }

    pub fn get_cached_db_sig(&self, db_path: &Path) -> Option<String> {
        let norm = Self::normalize_db_path(db_path);
        self.cached_db_sigs
            .read()
            .ok()
            .and_then(|m| m.get(&norm).cloned())
    }

    pub fn normalize_db_path(raw: &Path) -> PathBuf {
        let cleaned = strip_windows_unc_prefix(raw);
        if cleaned.exists() {
            match cleaned.canonicalize() {
                Ok(canon) => strip_windows_unc_prefix(&canon),
                Err(_) => cleaned,
            }
        } else {
            cleaned
        }
    }

    /// Opens or creates a `.pddb` database. Clean databases start with ZERO fake popups.
    pub fn open_or_create_db(
        &self,
        path: &Path,
        create_if_missing: bool,
        activate: bool,
    ) -> ApiResult<(PathBuf, Arc<RwLock<Database>>)> {
        self.open_or_create_db_with_progress(path, create_if_missing, activate, None)
    }

    /// Opens or creates a `.pddb` database while optionally reporting segment progress & cancellation.
    pub fn open_or_create_db_with_progress(
        &self,
        path: &Path,
        create_if_missing: bool,
        activate: bool,
        progress: Option<Arc<pd_storage::DbOpenProgress>>,
    ) -> ApiResult<(PathBuf, Arc<RwLock<Database>>)> {
        let is_manual = progress.is_none();
        if is_manual {
            if let Ok(mut g) = self.opening_db.lock() {
                if g.as_ref().is_some_and(|st| st.error.is_some()) {
                    *g = None;
                }
            }
        }
        let norm = Self::normalize_db_path(path);
        if is_manual && activate {
            let cancel_other = self
                .opening_db
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|st| !Self::same_db_path(&st.path, &norm)))
                .unwrap_or(false);
            if cancel_other {
                self.cancel_background_open_db();
            }
        }
        // Lock ordering: `deleting_dbs` -> `opening_db_paths`.
        let _open_guard = {
            let del = self
                .deleting_dbs
                .lock()
                .map_err(|_| ApiError::internal("delete lock poisoned"))?;
            if del.iter().any(|p| Self::same_db_path(p, &norm)) {
                return Err(ApiError::conflict(
                    "База данных сейчас удаляется — дождитесь завершения операции.",
                ));
            }
            let mut opening = self
                .opening_db_paths
                .lock()
                .map_err(|_| ApiError::internal("opening lock poisoned"))?;
            if opening.iter().any(|p| Self::same_db_path(p, &norm)) {
                return Err(ApiError::conflict(
                    "База данных уже открывается — дождитесь завершения.",
                ));
            }
            opening.insert(norm.clone());
            ActiveImportGuard {
                set: Arc::clone(&self.opening_db_paths),
                path: norm.clone(),
                idle_cv: None,
            }
        };
        if !create_if_missing && !norm.join("manifest.json").exists() {
            return Err(ApiError::not_found(format!(
                "database not found at {}",
                norm.display()
            )));
        }

        {
            let mut record_recent = false;
            let existing_res = {
                let mut mgr = self
                    .db_mgr
                    .write()
                    .map_err(|_| ApiError::internal("db manager lock poisoned"))?;
                let switched_active = (activate || mgr.active_path.is_none())
                    && mgr
                        .active_path
                        .as_deref()
                        .is_none_or(|p| !Self::same_db_path(p, &norm));
                mgr.databases.get(&norm).cloned().map(|existing| {
                    if activate || mgr.active_path.is_none() {
                        mgr.active_path = Some(norm.clone());
                        if switched_active {
                            self.active_db_epoch.fetch_add(1, Ordering::AcqRel);
                        }
                        record_recent = true;
                    }
                    (norm.clone(), existing, switched_active)
                })
            };
            if let Some((p, existing, switched_active)) = existing_res {
                if switched_active {
                    self.popup_events.clear();
                }
                if record_recent {
                    self.record_recent_db_best_effort(&p);
                    if activate {
                        self.evict_idle_inactive_dbs(&p);
                    }
                }
                return Ok((p, existing));
            }
        }

        let db = Database::open_or_create_with_progress(&norm, progress.clone())?;
        if progress
            .as_ref()
            .is_some_and(|p| p.cancel.load(Ordering::Relaxed))
        {
            return Err(ApiError::cancelled("database open cancelled"));
        }
        let _ = self.migrate_legacy_db_popups_if_needed(&db);
        self.migrate_legacy_db_aliases_if_needed(&db, &norm)?;
        #[cfg(feature = "cloud")]
        let _ = crate::handlers_bulochka::migrate_live_db_study_data_if_needed(self, &db, &norm);
        let canonical_norm = Self::normalize_db_path(&norm);
        crate::importer::cleanup_db_import_tmp(&canonical_norm);
        self.update_cached_db_meta(
            &canonical_norm,
            db.fast_live_hand_count(),
            Some(db.db_snapshot_sig()),
        );
        let arc_db = Arc::new(RwLock::new(db));

        if let Ok(mut c) = self.inactive_db_cache.lock() {
            c.remove(&canonical_norm);
        }
        self.clear_inactive_db_failed(&canonical_norm);
        let (final_arc, is_active_after_insert, switched_active) = {
            // Lock ordering: `deleting_dbs` -> `db_mgr`.
            let del = self
                .deleting_dbs
                .lock()
                .map_err(|_| ApiError::internal("delete lock poisoned"))?;
            if del.iter().any(|p| Self::same_db_path(p, &canonical_norm)) {
                return Err(ApiError::conflict(
                    "База данных сейчас удаляется — дождитесь завершения операции.",
                ));
            }
            if progress
                .as_ref()
                .is_some_and(|p| p.cancel.load(Ordering::Relaxed))
            {
                return Err(ApiError::cancelled("database open cancelled"));
            }
            let mut mgr = self
                .db_mgr
                .write()
                .map_err(|_| ApiError::internal("db manager lock poisoned"))?;
            if !is_manual
                && !activate
                && mgr
                    .active_path
                    .as_ref()
                    .is_some_and(|a| !Self::same_db_path(a, &canonical_norm))
            {
                if let Some(ref p) = progress {
                    p.cancel.store(true, Ordering::Relaxed);
                }
                drop(mgr);
                drop(del);
                drop(arc_db);
                return Err(ApiError::cancelled(
                    "background database open superseded by active database switch",
                ));
            }
            let switched_active = (activate || mgr.active_path.is_none())
                && mgr
                    .active_path
                    .as_deref()
                    .is_none_or(|p| !Self::same_db_path(p, &canonical_norm));
            let chosen = if let Some(existing) = mgr.databases.get(&canonical_norm).cloned() {
                existing
            } else {
                mgr.databases
                    .insert(canonical_norm.clone(), arc_db.clone());
                arc_db
            };
            let act = if activate || mgr.active_path.is_none() {
                mgr.active_path = Some(canonical_norm.clone());
                if switched_active {
                    self.active_db_epoch.fetch_add(1, Ordering::AcqRel);
                }
                true
            } else {
                false
            };
            (chosen, act, switched_active)
        };
        if switched_active {
            self.popup_events.clear();
        }
        if is_active_after_insert {
            self.record_recent_db_best_effort(&canonical_norm);
            self.evict_idle_inactive_dbs(&canonical_norm);
        } else {
            self.remember_recent_db_best_effort(&canonical_norm);
        }
        Ok((canonical_norm, final_arc))
    }

    /// Cancels any in-flight background database open and clears `opening_db`.
    pub fn cancel_background_open_db(&self) {
        if let Ok(mut g) = self.opening_db.lock() {
            if let Some(ref st) = *g {
                st.progress.cancel.store(true, Ordering::Relaxed);
            }
            *g = None;
        }
    }

    /// Signals cooperative shutdown across background workers, DB open, studies, imports, and compactions.
    pub fn signal_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.auto_import.shutdown.store(true, Ordering::Release);
        self.inactive_db_refresh_cancel
            .store(true, Ordering::Release);
        self.cancel_background_open_db();
        #[cfg(feature = "cloud")]
        if let Ok(map) = self.active_study_cancels.lock() {
            for flag in map.values() {
                flag.store(true, Ordering::Release);
            }
        }
        self.import_jobs.cancel_all();
        self.compact_jobs.cancel_all();
        self.export_jobs.cancel_all();
    }

    /// Cancels background DB open, inactive DB metadata refresh, auto-import, and manual DB writers,
    /// joining/awaiting all of them under a single shared absolute `deadline`.
    pub fn cancel_and_join_background_workers_by(&self, deadline: Instant) -> bool {
        self.signal_shutdown();
        if let Ok(mut q) = self.inactive_db_refresh_queue.lock() {
            let drained: Vec<PathBuf> = q.drain(..).collect();
            if !drained.is_empty() {
                if let Ok(mut r) = self.inactive_db_refreshing.lock() {
                    for p in &drained {
                        r.remove(p);
                    }
                }
            }
        }
        let mut all_done = true;
        for slot in [&self.opening_db_thread, &self.inactive_db_refresh_thread] {
            let handle = slot.lock().ok().and_then(|mut g| g.take());
            if let Some(h) = handle {
                while !h.is_finished() {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    std::thread::sleep(rem.min(Duration::from_millis(15)));
                }
                if h.is_finished() {
                    let _ = h.join();
                } else {
                    all_done = false;
                }
            }
        }
        if !self.auto_import.wait_idle_by(deadline) {
            all_done = false;
        }
        if !self.wait_active_db_writers_idle_by(deadline) {
            all_done = false;
        }
        loop {
            #[cfg(feature = "cloud")]
            let bulochka_busy = self
                .active_bulochka_uploads
                .lock()
                .map(|g| !g.is_empty())
                .unwrap_or(false);
            #[cfg(not(feature = "cloud"))]
            let bulochka_busy = false;
            let delete_busy = self
                .deleting_dbs
                .lock()
                .map(|g| !g.is_empty())
                .unwrap_or(false);
            if !bulochka_busy && !delete_busy {
                break;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                all_done = false;
                break;
            }
            std::thread::sleep(rem.min(Duration::from_millis(15)));
        }
        all_done
    }

    /// Cancels any active background database open and joins its worker thread up to `timeout`.
    pub fn cancel_and_join_background_open_db(&self, timeout: Duration) {
        let _ = self.cancel_and_join_background_workers_by(Instant::now() + timeout);
    }

    /// Starts opening a large `.pddb` asynchronously on a dedicated OS thread (`h2n5-db-open`),
    /// exposing live progress via `/api/health`. Only activates the DB on completion if the user
    /// has not already activated another DB in the meantime.
    pub fn start_background_open_db(self: &Arc<Self>, db_path: PathBuf) {
        let progress = Arc::new(pd_storage::DbOpenProgress::default());
        {
            if let Ok(mut prev_h) = self.opening_db_thread.lock() {
                if let Some(old) = prev_h.take() {
                    if old.is_finished() {
                        let _ = old.join();
                    }
                }
            }
            if let Ok(mut g) = self.opening_db.lock() {
                if let Some(ref prev) = *g {
                    prev.progress.cancel.store(true, Ordering::Relaxed);
                }
                *g = Some(OpeningDbStatus {
                    path: db_path.clone(),
                    progress: Arc::clone(&progress),
                    error: None,
                });
            }
        }
        let state_cl = Arc::clone(self);
        let progress_cl = Arc::clone(&progress);
        let path_cl = db_path.clone();
        let spawn_res = std::thread::Builder::new()
            .name("h2n5-db-open".to_string())
            .spawn(move || {
                match state_cl.open_or_create_db_with_progress(
                    &path_cl,
                    true,
                    false,
                    Some(Arc::clone(&progress_cl)),
                ) {
                    Ok(_) => {
                        if let Ok(mut g) = state_cl.opening_db.lock() {
                            if g.as_ref()
                                .is_some_and(|st| Arc::ptr_eq(&st.progress, &progress_cl))
                            {
                                *g = None;
                            }
                        }
                    }
                    Err(e) => {
                        let cancelled = progress_cl.cancel.load(Ordering::Relaxed);
                        if let Ok(mut g) = state_cl.opening_db.lock() {
                            if g.as_ref()
                                .is_some_and(|st| Arc::ptr_eq(&st.progress, &progress_cl))
                            {
                                if cancelled {
                                    *g = None;
                                } else if let Some(ref mut st) = *g {
                                    st.error = Some(e.message);
                                }
                            }
                        }
                    }
                }
            });
        match spawn_res {
            Ok(join_handle) => {
                if let Ok(mut g) = self.opening_db_thread.lock() {
                    *g = Some(join_handle);
                }
            }
            Err(err) => {
                if let Ok(mut g) = self.opening_db.lock() {
                    if g.as_ref()
                        .is_some_and(|st| Arc::ptr_eq(&st.progress, &progress))
                    {
                        if let Some(ref mut st) = *g {
                            st.error = Some(format!("failed to spawn db open thread: {err}"));
                        }
                    }
                }
            }
        }
    }

    fn record_recent_db_best_effort(&self, path: &Path) {
        let clean = strip_windows_unc_prefix_str(&path.display().to_string());
        if let Ok(mut cfg) = self.global_config.lock() {
            let _ = cfg.push_recent_db(&clean, 32);
        }
    }

    fn remember_recent_db_best_effort(&self, path: &Path) {
        let clean = strip_windows_unc_prefix_str(&path.display().to_string());
        if let Ok(mut cfg) = self.global_config.lock() {
            let _ = cfg.remember_recent_db(&clean, 32);
        }
    }

    /// Returns deduplicated, normalized paths from `config.sqlite::recent_dbs` that still exist on disk,
    /// automatically pruning stale/deleted entries so startup stays fast and clean.
    pub fn saved_recent_db_paths(&self) -> Vec<PathBuf> {
        let raw_list = self
            .global_config
            .lock()
            .ok()
            .and_then(|cfg| cfg.get_recent_dbs().ok())
            .unwrap_or_default();
        let raw_len = raw_list.len();
        let mut out = Vec::new();
        let mut clean_strings = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for s in raw_list {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                continue;
            }
            let p = Self::normalize_db_path(Path::new(trimmed));
            if !p.join("manifest.json").is_file() {
                continue;
            }
            let key = {
                let raw = p.display().to_string();
                #[cfg(windows)]
                {
                    raw.to_ascii_lowercase()
                }
                #[cfg(not(windows))]
                {
                    raw
                }
            };
            if seen.insert(key) {
                clean_strings.push(strip_windows_unc_prefix_str(&p.display().to_string()));
                out.push(p);
            }
        }
        if clean_strings.len() < raw_len {
            if let Ok(mut cfg) = self.global_config.lock() {
                let _ = cfg.set_recent_dbs(&clean_strings);
            }
        }
        out
    }

    /// Permanently deletes an inactive `.pddb` database from memory, `recent_dbs`, AND disk.
    /// Enforces strict safety guards: refuses active DB, active import, concurrent readers, symlinks,
    /// and any directory that is not a genuine `.pddb` folder containing `manifest.json`.
    /// Atomically renames the folder to a sibling trash name BEFORE deleting files so locked Windows
    /// handles fail cleanly with ZERO partial-deletion corruption!
    pub fn delete_database(&self, path: &Path) -> ApiResult<u64> {
        let raw_trimmed = path
            .to_string_lossy()
            .trim_end_matches(|c| c == '\\' || c == '/')
            .to_string();
        let cleaned = strip_windows_unc_prefix(Path::new(&raw_trimmed));
        if let Ok(md) = std::fs::symlink_metadata(&cleaned) {
            if md.file_type().is_symlink() {
                return Err(ApiError::bad_request(
                    "Нельзя удалять символическую ссылку вместо папки базы .pddb.",
                ));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                if (md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    return Err(ApiError::bad_request(
                        "Нельзя удалять символическую ссылку или junction вместо папки базы .pddb.",
                    ));
                }
            }
        }
        let norm = Self::normalize_db_path(&cleaned);
        let raw_clean = strip_windows_unc_prefix_str(&raw_trimmed);
        let norm_clean = strip_windows_unc_prefix_str(&norm.display().to_string());

        let same_path = |p: &Path| -> bool { Self::same_db_path(p, &norm) };

        // 0. Acquire exclusive deletion lockout atomically across `opening_db_paths` & `active_import_dbs`.
        // Lock ordering: `deleting_dbs` -> `opening_db_paths`, `deleting_dbs` -> `active_import_dbs`.
        let _del_guard = {
            let mut del = self
                .deleting_dbs
                .lock()
                .map_err(|_| ApiError::internal("delete lock poisoned"))?;
            if del.iter().any(|p| same_path(p)) {
                return Err(ApiError::conflict(
                    "Удаление этой базы данных уже выполняется.",
                ));
            }
            {
                let opening = self
                    .opening_db_paths
                    .lock()
                    .map_err(|_| ApiError::internal("opening lock poisoned"))?;
                if opening.iter().any(|p| same_path(p)) {
                    return Err(ApiError::conflict(
                        "База сейчас открывается — дождитесь завершения или отмените открытие.",
                    ));
                }
            }
            {
                let imports = self
                    .active_import_dbs
                    .lock()
                    .map_err(|_| ApiError::internal("import lock poisoned"))?;
                if imports.iter().any(|p| same_path(p)) {
                    return Err(ApiError::conflict(
                        "Нельзя удалить базу во время активного импорта — сначала остановите импорт.",
                    ));
                }
            }
            del.insert(norm.clone());
            ActiveImportGuard {
                set: Arc::clone(&self.deleting_dbs),
                path: norm.clone(),
                idle_cv: None,
            }
        };

        // 1. Dequeue target from background `h2n5-db-meta` refresh and briefly wait if it is
        //    currently reading this exact DB's `meta.sqlite` (prevents Windows Sharing Violation).
        if let Ok(mut q) = self.inactive_db_refresh_queue.lock() {
            q.retain(|p| !same_path(p));
        }
        let is_cur = self
            .inactive_db_refresh_current
            .lock()
            .ok()
            .is_some_and(|c| c.as_deref().is_some_and(same_path));
        if !is_cur {
            if let Ok(mut r) = self.inactive_db_refreshing.lock() {
                r.retain(|k| !same_path(k));
            }
        }
        {
            let wait_deadline = Instant::now() + Duration::from_millis(2000);
            loop {
                let busy_cur = self
                    .inactive_db_refresh_current
                    .lock()
                    .ok()
                    .is_some_and(|c| c.as_deref().is_some_and(same_path));
                if !busy_cur {
                    break;
                }
                if Instant::now() >= wait_deadline {
                    return Err(ApiError::conflict(
                        "База данных сейчас индексируется — повторите удаление через секунду.",
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }

        // 2. Validate that the target is a genuine `.pddb` folder (if it still exists on disk)
        let exists_on_disk = norm.exists();
        if exists_on_disk {
            let is_pddb_name = norm
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_ascii_lowercase().ends_with(".pddb"));
            if !norm.is_dir() || !is_pddb_name || !norm.join("manifest.json").is_file() {
                return Err(ApiError::bad_request(
                    "Можно удалять только корректную папку базы .pddb.",
                ));
            }
        }

        // 3. Refuse if active OR if any concurrent reader still holds a cloned Arc<RwLock<Database>>;
        //    only detach & drop when `db_mgr` holds the sole strong reference so Windows releases
        //    all mmap / SQLite file locks cleanly before touching disk!
        let dropped_handles: Vec<Arc<RwLock<Database>>> = {
            let mut mgr = self
                .db_mgr
                .write()
                .map_err(|_| ApiError::internal("db manager lock poisoned"))?;
            if let Some(ref active) = mgr.active_path {
                if same_path(active) {
                    return Err(ApiError::bad_request(
                        "Нельзя удалить активную базу — сначала переключитесь на другую базу.",
                    ));
                }
            }
            let matching_keys: Vec<PathBuf> = mgr
                .databases
                .keys()
                .filter(|k| same_path(k))
                .cloned()
                .collect();
            for k in &matching_keys {
                if let Some(db_arc) = mgr.databases.get(k) {
                    if Arc::strong_count(db_arc) > 1 {
                        return Err(ApiError::conflict(
                            "База данных сейчас используется другим запросом — повторите удаление через секунду.",
                        ));
                    }
                }
            }
            let mut removed = Vec::with_capacity(matching_keys.len());
            for k in matching_keys {
                if let Some(db_arc) = mgr.databases.remove(&k) {
                    removed.push(db_arc);
                }
            }
            removed
        };
        drop(dropped_handles);

        // 4. Atomically rename the folder to a sibling trash path BEFORE deleting any file.
        //    On Windows, renaming a directory fails immediately if ANY file inside is locked
        //    by another process — guaranteeing zero partial-deletion corruption!
        let mut freed_bytes = 0u64;
        if exists_on_disk {
            let seg_dir = norm.join("segments");
            let seg_probe_count = std::fs::read_dir(&seg_dir)
                .map(|rd| rd.take(17).count())
                .unwrap_or(0);
            let async_large_purge = seg_probe_count > 16;

            freed_bytes = if async_large_purge {
                self.inactive_db_cache
                    .lock()
                    .ok()
                    .and_then(|c| {
                        c.iter()
                            .find(|(k, _)| same_path(k))
                            .map(|(_, (_, dto))| dto.disk_bytes)
                    })
                    .unwrap_or(0)
            } else {
                crate::importer::dir_size_bytes(&norm)
            };

            let parent = norm.parent().unwrap_or_else(|| Path::new("."));
            let fname = norm
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("db.pddb");
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let trash_dir = parent.join(format!(
                ".{fname}.deleting.{}.{}",
                std::process::id(),
                nonce
            ));

            let mut rename_err: Option<std::io::Error> = None;
            for attempt in 0..4u32 {
                match std::fs::rename(&norm, &trash_dir) {
                    Ok(()) => {
                        rename_err = None;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        rename_err = None;
                        break;
                    }
                    Err(e) => {
                        rename_err = Some(e);
                        if attempt < 3 {
                            std::thread::sleep(std::time::Duration::from_millis(60));
                        }
                    }
                }
            }
            if let Some(err) = rename_err {
                return Err(ApiError::conflict(format!(
                    "Не удалось удалить папку базы с диска (файлы открыты в другой программе, база сохранена нетронутой): {err}"
                )));
            }

            if async_large_purge && trash_dir.exists() {
                let trash_bg = trash_dir.clone();
                if std::thread::Builder::new()
                    .name("pd-db-purge".into())
                    .spawn(move || purge_trash_dir_parallel(&trash_bg))
                    .is_err()
                {
                    purge_trash_dir_parallel(&trash_dir);
                }
            } else {
                let mut remove_err: Option<std::io::Error> = None;
                for attempt in 0..4u32 {
                    match std::fs::remove_dir_all(&trash_dir) {
                        Ok(()) => {
                            remove_err = None;
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            remove_err = None;
                            break;
                        }
                        Err(e) => {
                            remove_err = Some(e);
                            if attempt < 3 {
                                std::thread::sleep(std::time::Duration::from_millis(60));
                            }
                        }
                    }
                }
                if let Some(err) = remove_err {
                    // Best-effort restore so the user never ends up with a hidden `.deleting` dir
                    let _ = std::fs::rename(&trash_dir, &norm);
                    return Err(ApiError::conflict(format!(
                        "Не удалось удалить папку базы с диска (возможно, файлы открыты в другой программе): {err}"
                    )));
                }
            }
        }

        // 5. Purge caches & persisted recent_dbs / last_db_path ONLY after disk deletion succeeded!
        if let Ok(mut q) = self.inactive_db_refresh_queue.lock() {
            q.retain(|k| !same_path(k));
        }
        if let Ok(mut r) = self.inactive_db_refreshing.lock() {
            r.retain(|k| !same_path(k));
        }
        if let Ok(mut c) = self.inactive_db_cache.lock() {
            c.retain(|k, _| !same_path(k));
        }
        self.clear_inactive_db_failed(&norm);
        if let Ok(mut c) = self.cached_db_hands.lock() {
            c.retain(|k, _| !same_path(k));
        }
        if let Ok(mut c) = self.cached_db_sigs.write() {
            c.retain(|k, _| !same_path(k));
        }
        self.invalidate_db_caches(&norm_clean);
        if let Ok(mut cfg) = self.global_config.lock() {
            let _ = cfg.remove_recent_db(&norm_clean);
            if raw_clean != norm_clean {
                let _ = cfg.remove_recent_db(&raw_clean);
            }
            if let Ok(Some(last)) = cfg.get_setting(pd_storage::SETTING_LAST_DB_PATH) {
                if same_path(Path::new(&last)) {
                    let _ = cfg.set_setting(pd_storage::SETTING_LAST_DB_PATH, "");
                }
            }
            if let Ok(Some(raw_cache)) =
                cfg.get_setting(pd_storage::SETTING_DB_SUMMARIES_CACHE)
            {
                if let Ok(mut map) =
                    serde_json::from_str::<std::collections::HashMap<String, serde_json::Value>>(
                        &raw_cache,
                    )
                {
                    let prev_len = map.len();
                    map.retain(|k, _| !same_path(Path::new(k)));
                    if map.len() != prev_len {
                        if let Ok(json) = serde_json::to_string(&map) {
                            let _ = cfg.set_setting(pd_storage::SETTING_DB_SUMMARIES_CACHE, &json);
                        }
                    }
                }
            }
        }

        Ok(freed_bytes)
    }

    pub fn set_active_db(&self, path: &Path) -> ApiResult<(PathBuf, Arc<RwLock<Database>>)> {
        if let Ok(mut g) = self.opening_db.lock() {
            if g.as_ref().is_some_and(|st| st.error.is_some()) {
                *g = None;
            }
        }
        let norm = Self::normalize_db_path(path);
        if self.is_db_deleting(&norm) {
            return Err(ApiError::conflict(
                "База данных сейчас удаляется — дождитесь завершения операции.",
            ));
        }
        {
            let (existing, switched_active) = {
                let mut mgr = self
                    .db_mgr
                    .write()
                    .map_err(|_| ApiError::internal("db manager lock poisoned"))?;
                let switched = mgr
                    .active_path
                    .as_deref()
                    .is_none_or(|p| !Self::same_db_path(p, &norm));
                let ex = mgr.databases.get(&norm).cloned().map(|existing| {
                    mgr.active_path = Some(norm.clone());
                    if switched {
                        self.active_db_epoch.fetch_add(1, Ordering::AcqRel);
                    }
                    existing
                });
                (ex, switched)
            };
            if let Some(existing) = existing {
                if switched_active {
                    self.popup_events.clear();
                }
                self.record_recent_db_best_effort(&norm);
                self.evict_idle_inactive_dbs(&norm);
                return Ok((norm, existing));
            }
        }
        let should_cancel_other_open = self
            .opening_db
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|st| !Self::same_db_path(&st.path, &norm)))
            .unwrap_or(false);
        if should_cancel_other_open {
            self.cancel_background_open_db();
        }

        // Expose live segment progress on `/api/health` while opening an uncached DB from disk.
        let same_in_flight = self
            .opening_db_paths
            .lock()
            .ok()
            .is_some_and(|g| g.iter().any(|p| Self::same_db_path(p, &norm)));

        struct OpeningDbGuard<'a> {
            state: &'a AppState,
            progress: Arc<pd_storage::DbOpenProgress>,
        }
        impl Drop for OpeningDbGuard<'_> {
            fn drop(&mut self) {
                if let Ok(mut g) = self.state.opening_db.lock() {
                    if g.as_ref()
                        .is_some_and(|st| Arc::ptr_eq(&st.progress, &self.progress))
                    {
                        *g = None;
                    }
                }
            }
        }

        let mut progress_opt: Option<Arc<pd_storage::DbOpenProgress>> = None;
        let _opening_guard = if !same_in_flight && norm.join("manifest.json").is_file() {
            let progress = Arc::new(pd_storage::DbOpenProgress::default());
            if let Ok(raw) = std::fs::read_to_string(norm.join("manifest.json")) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(n) = v
                        .get("active_segments")
                        .and_then(|s| s.as_array())
                        .map(|a| a.len())
                    {
                        progress.segments_total.store(n, Ordering::Relaxed);
                    }
                }
            }
            if let Ok(mut g) = self.opening_db.lock() {
                *g = Some(OpeningDbStatus {
                    path: norm.clone(),
                    progress: Arc::clone(&progress),
                    error: None,
                });
            }
            progress_opt = Some(Arc::clone(&progress));
            Some(OpeningDbGuard {
                state: self,
                progress,
            })
        } else {
            None
        };

        self.open_or_create_db_with_progress(&norm, false, true, progress_opt)
    }

    /// Drops idle inactive `.pddb` handles from `db_mgr` when switching active DBs so
    /// switching between large (200M–800M+) databases never piles multiple mmap/player caches in RAM.
    /// Any DB with an in-flight import, Bulochka upload, or compaction job is spared until idle.
    pub fn evict_idle_inactive_dbs(&self, keep_active: &Path) {
        let mut busy: Vec<PathBuf> = Vec::new();
        if let Ok(g) = self.active_import_dbs.lock() {
            busy.extend(g.iter().cloned());
        }
        #[cfg(feature = "cloud")]
        if let Ok(g) = self.active_bulochka_uploads.lock() {
            busy.extend(g.iter().cloned());
        }
        if let Ok(g) = self.opening_db_paths.lock() {
            busy.extend(g.iter().cloned());
        }
        busy.extend(self.compact_jobs.running_db_paths());
        busy.extend(self.export_jobs.running_db_paths());

        let mut evicted: Vec<Arc<RwLock<Database>>> = Vec::new();
        if let Ok(mut mgr) = self.db_mgr.write() {
            let current_active = mgr.active_path.clone();
            let remove_keys: Vec<PathBuf> = mgr
                .databases
                .iter()
                .filter(|(k, arc)| {
                    Arc::strong_count(arc) <= 1
                        && !Self::same_db_path(k, keep_active)
                        && !current_active
                            .as_deref()
                            .is_some_and(|a| Self::same_db_path(k, a))
                        && !busy.iter().any(|b| Self::same_db_path(b, k))
                })
                .map(|(k, _)| k.clone())
                .collect();
            for k in remove_keys {
                if let Some(arc) = mgr.databases.remove(&k) {
                    evicted.push(arc);
                }
            }
        }
        let evicted_any = !evicted.is_empty();
        // Explicitly drop evicted DB handles strictly off `db_mgr` lock.
        drop(evicted);
        if evicted_any {
            self.popup_events.clear();
        }
    }

    pub fn active_db(&self) -> ApiResult<(PathBuf, Arc<RwLock<Database>>)> {
        let mgr = self
            .db_mgr
            .read()
            .map_err(|_| ApiError::internal("db manager lock poisoned"))?;
        let Some(ref active) = mgr.active_path else {
            return Err(ApiError::no_active_db());
        };
        let Some(db) = mgr.databases.get(active).cloned() else {
            return Err(ApiError::no_active_db());
        };
        Ok((active.clone(), db))
    }

    pub fn active_db_with_epoch(&self) -> ApiResult<(PathBuf, Arc<RwLock<Database>>, u64)> {
        let mgr = self
            .db_mgr
            .read()
            .map_err(|_| ApiError::internal("db manager lock poisoned"))?;
        let Some(ref active) = mgr.active_path else {
            return Err(ApiError::no_active_db());
        };
        let Some(db) = mgr.databases.get(active).cloned() else {
            return Err(ApiError::no_active_db());
        };
        let epoch = self.active_db_epoch.load(Ordering::Acquire);
        Ok((active.clone(), db, epoch))
    }

    pub fn list_registered_dbs(
        &self,
    ) -> ApiResult<(Option<PathBuf>, Vec<(PathBuf, Arc<RwLock<Database>>)>)> {
        let mgr = self
            .db_mgr
            .read()
            .map_err(|_| ApiError::internal("db manager lock poisoned"))?;
        let active = mgr.active_path.clone();
        let list = mgr
            .databases
            .iter()
            .map(|(p, db)| (p.clone(), db.clone()))
            .collect();
        Ok((active, list))
    }

    /// Returns the configured Hand2Note 3 Config folder, or `None` when explicitly disconnected
    /// or absent on a clean open-source install.
    pub fn effective_h2n_config_dir_opt(&self) -> Option<PathBuf> {
        if let Ok(cfg) = self.global_config.lock() {
            if let Ok(Some(saved)) = cfg.get_setting(SETTING_H2N_CONFIG_DIR) {
                let trimmed = saved.trim();
                if trimmed.is_empty() {
                    return None;
                }
                return Some(PathBuf::from(trimmed));
            }
        }
        if self.config.default_h2n_config.is_dir() {
            Some(self.config.default_h2n_config.clone())
        } else {
            None
        }
    }

    pub fn effective_h2n_config_dir(&self) -> PathBuf {
        self.effective_h2n_config_dir_opt()
            .unwrap_or_else(|| self.config.default_h2n_config.clone())
    }

    pub fn sizing_buckets(&self) -> SizingBucketsConfig {
        if let Ok(cfg) = self.global_config.lock() {
            if let Ok(Some(raw)) = cfg.get_setting(SETTING_SIZING_BUCKETS) {
                if let Ok(parsed) = serde_json::from_str::<SizingBucketsConfig>(&raw) {
                    return parsed.sanitized();
                }
            }
        }
        SizingBucketsConfig::default()
    }

    pub fn ui_language(&self) -> String {
        if let Ok(cfg) = self.global_config.lock() {
            if let Ok(Some(raw)) = cfg.get_setting(SETTING_UI_LANGUAGE) {
                let norm = raw.trim().to_ascii_lowercase();
                if norm == "en" || norm == "ru" {
                    return norm;
                }
            }
        }
        "ru".to_string()
    }

    pub fn ui_theme(&self) -> String {
        if let Ok(cfg) = self.global_config.lock() {
            if let Ok(Some(raw)) = cfg.get_setting(SETTING_UI_THEME) {
                let norm = raw.trim().to_ascii_lowercase();
                if matches!(norm.as_str(), "dark" | "light" | "neon" | "aqua") {
                    return norm;
                }
            }
        }
        "dark".to_string()
    }

    pub fn antifraud_profile_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Ok(cfg) = self.global_config.lock() {
            if let Ok(Some(custom)) = cfg.get_setting(SETTING_ANTIFRAUD_PROFILES_DIR) {
                let trimmed = custom.trim();
                if !trimmed.is_empty() {
                    dirs.push(PathBuf::from(trimmed));
                }
            }
        }
        if let Some(parent) = self.config_path.parent() {
            if !parent.as_os_str().is_empty() {
                dirs.push(parent.join("antifraud-profiles"));
            }
        }
        dirs
    }

    pub fn resolve_dll_path(&self) -> Option<PathBuf> {
        if let Some(ref p) = self.config.dll_path {
            if p.is_file() {
                return Some(strip_windows_unc_prefix(p));
            }
        }
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("pokerdesk.dll"));
            }
        }
        candidates.extend([
            PathBuf::from("dist/pokerdesk.dll"),
            PathBuf::from("target/release/pokerdesk.dll"),
            PathBuf::from("target/debug/pokerdesk.dll"),
            PathBuf::from("target/release/pd_ffi.dll"),
            PathBuf::from("target/debug/pd_ffi.dll"),
        ]);
        for c in candidates {
            if c.is_file() {
                let resolved = c.canonicalize().unwrap_or(c);
                return Some(strip_windows_unc_prefix(&resolved));
            }
        }
        None
    }

    /// Resolves the `bindings/python` directory containing `pokerdesk.py` so materialized/portable
    /// research scripts can `import pokerdesk` regardless of where the script file lives on disk.
    pub fn resolve_python_sdk_dir(&self) -> Option<PathBuf> {
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            let mut cur = exe.parent();
            for _ in 0..5 {
                let Some(dir) = cur else { break };
                candidates.push(dir.join("bindings").join("python"));
                cur = dir.parent();
            }
        }
        candidates.extend([
            PathBuf::from("bindings/python"),
            PathBuf::from("../bindings/python"),
            PathBuf::from("../../bindings/python"),
        ]);
        for c in candidates {
            if c.join("pokerdesk.py").is_file() {
                let resolved = c.canonicalize().unwrap_or(c);
                return Some(strip_windows_unc_prefix(&resolved));
            }
        }
        None
    }

    /// Resolves `docs/AGENT-RESEARCH-AND-STATS-GUIDE.md` next to the running binary or workspace root.
    pub fn resolve_agent_guide_path(&self) -> Option<PathBuf> {
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            let mut cur = exe.parent();
            for _ in 0..5 {
                if let Some(dir) = cur {
                    candidates.push(dir.join("docs").join("AGENT-RESEARCH-AND-STATS-GUIDE.md"));
                    cur = dir.parent();
                } else {
                    break;
                }
            }
        }
        candidates.extend([
            PathBuf::from("docs/AGENT-RESEARCH-AND-STATS-GUIDE.md"),
            PathBuf::from("../docs/AGENT-RESEARCH-AND-STATS-GUIDE.md"),
            PathBuf::from("../../docs/AGENT-RESEARCH-AND-STATS-GUIDE.md"),
        ]);
        for c in candidates {
            if c.is_file() {
                let resolved = c.canonicalize().unwrap_or(c);
                return Some(strip_windows_unc_prefix(&resolved));
            }
        }
        None
    }

    /// Directory next to `config.sqlite` where embedded script code from portable research presets
    /// is materialized when the original local `.py` path is absent (e.g. on another PC).
    pub fn preset_scripts_dir(&self) -> PathBuf {
        self.config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("preset_scripts"))
            .unwrap_or_else(|| PathBuf::from("preset_scripts"))
    }

    /// Migrates real user-imported (non-builtin) popups from a legacy v1 `.pddb` into shared
    /// `GlobalConfigStore` if not already present by name. Never migrates fake `"builtin"` popups.
    pub fn migrate_legacy_db_popups_if_needed(&self, db: &Database) -> ApiResult<usize> {
        let legacy_popups = db.list_popups()?;
        if legacy_popups.is_empty() {
            return Ok(0);
        }
        let mut cfg = self
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        let mut migrated = 0usize;
        for rec in legacy_popups {
            if rec.source.eq_ignore_ascii_case("builtin") {
                continue;
            }
            let clean_name = strip_nul(&rec.name);
            if clean_name == "Hand2Note 5 Core Popup" || clean_name == "PokerDesk Core Popup" {
                continue;
            }
            if cfg.get_popup_by_name(&clean_name)?.is_none() {
                cfg.upsert_popup(&clean_name, &rec.source, &rec.layout_json, &rec.theme_json)?;
                migrated += 1;
            }
        }
        Ok(migrated)
    }

    /// One-time migration of legacy per-DB aliases (`meta.sqlite::aliases`) into shared
    /// `GlobalConfigStore` (`config.sqlite::aliases`) so aliases persist across all DBs and restarts.
    /// Records each migrated DB path in `config.sqlite` so later alias deletions never resurrect.
    pub fn migrate_legacy_db_aliases_if_needed(&self, db: &Database, db_path: &Path) -> ApiResult<usize> {
        let db_key = {
            let s = strip_windows_unc_prefix_str(&Self::normalize_db_path(db_path).display().to_string());
            #[cfg(windows)]
            {
                s.to_ascii_lowercase()
            }
            #[cfg(not(windows))]
            {
                s
            }
        };

        let mut migrated_dbs: Vec<String> = {
            let cfg = self
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.get_setting(SETTING_LEGACY_ALIASES_MIGRATED_DBS)?
                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                .unwrap_or_default()
        };
        if migrated_dbs.iter().any(|p| p == &db_key) {
            return Ok(0);
        }

        let legacy_aliases = db.list_aliases()?;
        // Resolve all `db.try_player_name_owned(...)` member enrichments BEFORE acquiring `global_config.lock()`,
        // avoiding any full-table `players` load on large DBs.
        let mut prepared_aliases: Vec<(String, String)> = Vec::with_capacity(legacy_aliases.len());
        for rec in legacy_aliases {
            let clean_name = strip_nul(&rec.name).trim().to_string();
            if clean_name.is_empty() {
                continue;
            }
            let arr = parse_alias_members_array(&rec.name, &rec.members_json)?;
            let mut normalized = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(pid) = item.as_u64() {
                    if let Some((r, n)) = db.try_player_name_owned(pid)? {
                        normalized.push(serde_json::json!({
                            "player_id": pid,
                            "room_id": r as u8,
                            "room": r.as_str(),
                            "name": n,
                            "player_name": n,
                            "min_timestamp_utc": null,
                            "max_timestamp_utc": null,
                        }));
                    } else {
                        normalized.push(serde_json::json!({ "player_id": pid }));
                    }
                } else if let Some(obj) = item.as_object() {
                    let pid = obj.get("player_id").and_then(|v| v.as_u64());
                    let mut rid = pd_storage::resolve_alias_member_room(obj).map(|r| r as u8);
                    let mut room_s = rid
                        .map(pd_model::Room::from_u8)
                        .filter(|r| *r != pd_model::Room::Unknown)
                        .map(|r| r.as_str().to_string())
                        .or_else(|| obj.get("room").and_then(|v| v.as_str()).map(String::from));
                    let mut pname = pd_storage::resolve_alias_member_name(obj).map(String::from);
                    if let Some(p) = pid {
                        if let Some((r, n)) = db.try_player_name_owned(p)? {
                            rid.get_or_insert(r as u8);
                            room_s.get_or_insert_with(|| r.as_str().to_string());
                            pname.get_or_insert(n);
                        }
                    }
                    if room_s.is_none() {
                        if let Some(id) = rid {
                            room_s = Some(pd_model::Room::from_u8(id).as_str().to_string());
                        }
                    }
                    normalized.push(serde_json::json!({
                        "player_id": pid,
                        "room_id": rid,
                        "room": room_s,
                        "name": pname,
                        "player_name": pname,
                        "min_timestamp_utc": obj.get("min_timestamp_utc").or_else(|| obj.get("from_ts")).and_then(|v| v.as_i64()),
                        "max_timestamp_utc": obj.get("max_timestamp_utc").or_else(|| obj.get("to_ts")).and_then(|v| v.as_i64()),
                    }));
                }
            }
            let norm_json = serde_json::to_string(&normalized)?;
            prepared_aliases.push((clean_name, norm_json));
        }

        let mut cfg = self
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        let mut migrated = 0usize;
        for (clean_name, norm_json) in prepared_aliases {
            if cfg.get_alias_by_name(&clean_name)?.is_some() {
                continue;
            }
            cfg.upsert_alias(&clean_name, &norm_json)?;
            migrated += 1;
        }
        migrated_dbs.push(db_key);
        if migrated_dbs.len() > 256 {
            let drain = migrated_dbs.len() - 256;
            migrated_dbs.drain(0..drain);
        }
        let raw = serde_json::to_string(&migrated_dbs)?;
        cfg.set_setting(SETTING_LEGACY_ALIASES_MIGRATED_DBS, &raw)?;
        Ok(migrated)
    }

    pub fn get_global_alias(&self, alias_id: i64) -> ApiResult<Option<pd_storage::AliasRecord>> {
        let cfg = self
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        Ok(cfg.get_alias(alias_id)?)
    }

    pub fn invalidate_db_caches(&self, db_path_str: &str) {
        self.popup_events.clear();
        let clean = strip_windows_unc_prefix_str(db_path_str);
        if let Ok(mut c) = self.popup_eval_cache.lock() {
            c.invalidate_db(&clean);
        }
        if let Ok(mut c) = self.inspect_stat_cache.lock() {
            c.invalidate_db(&clean);
        }
        if let Ok(mut c) = self.pots_report_index_cache.lock() {
            c.invalidate_db(&clean);
        }
        if let Ok(mut c) = self.mtt_entries_cache.lock() {
            c.invalidate_db(&clean);
        }
    }

    /// Invalidates ONLY evaluated popup & cell-inspector caches (e.g. after alias edits)
    /// without throwing away parsed/compiled popup definitions (`popup_cache`, `popup_meta_cache`).
    pub fn invalidate_eval_caches_only(&self) {
        self.cache_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut e) = self.popup_eval_cache.lock() {
            e.clear();
        }
        if let Ok(mut ic) = self.inspect_stat_cache.lock() {
            ic.clear();
        }
    }

    pub fn invalidate_popup_caches(&self) {
        self.cache_epoch.fetch_add(1, Ordering::AcqRel);
        self.popup_events.clear();
        if let Ok(mut c) = self.popup_cache.lock() {
            c.clear();
        }
        if let Ok(mut m) = self.popup_meta_cache.lock() {
            m.clear();
        }
        if let Ok(mut hc) = self.h2n_stat_owner_cache.lock() {
            hc.clear();
        }
        if let Ok(mut sc) = self.popup_search_stats_cache.lock() {
            sc.clear();
        }
        if let Ok(mut e) = self.popup_eval_cache.lock() {
            e.clear();
        }
        if let Ok(mut ic) = self.inspect_stat_cache.lock() {
            ic.clear();
        }
        if let Ok(mut pc) = self.pots_report_index_cache.lock() {
            pc.clear();
        }
        if let Ok(mut mc) = self.mtt_entries_cache.lock() {
            mc.clear();
        }
        if let Ok(mut qc) = self.quick_stats_game_cache.lock() {
            qc.clear();
        }
    }

    pub fn cache_popup_meta(&self, key: (i64, i64), meta: CachedPopupListMeta) {
        if let Ok(mut mcache) = self.popup_meta_cache.lock() {
            mcache.retain(|&(pid, _), _| pid != key.0);
            while !mcache.contains_key(&key) && mcache.len() >= POPUP_META_CACHE_CAP {
                let Some(evict) = mcache.keys().min_by_key(|k| (k.1, k.0)).copied() else {
                    break;
                };
                mcache.remove(&evict);
            }
            mcache.insert(key, meta);
        }
    }

    pub fn cache_h2n_catalog(&self, path: PathBuf, catalog: Arc<H2nConfigCatalog>) {
        if let Ok(mut cache) = self.h2n_cache.lock() {
            if !cache.contains_key(&path) && cache.len() >= H2N_CACHE_CAP {
                if let Some(evict) = cache.keys().next().cloned() {
                    cache.remove(&evict);
                }
            }
            cache.insert(path, catalog);
        }
    }

    pub fn cache_inactive_db_summary(
        &self,
        path: PathBuf,
        stamp: u64,
        dto: crate::handlers_db::DatabaseInfoDto,
    ) {
        if let Ok(mut c) = self.inactive_db_cache.lock() {
            if !c.contains_key(&path) && c.len() >= INACTIVE_DB_CACHE_CAP {
                if let Some(evict) = c.iter().min_by_key(|(_, (st, _))| *st).map(|(k, _)| k.clone()) {
                    c.remove(&evict);
                }
            }
            c.insert(path, (stamp, dto));
        }
    }

    /// Checks SQLite `PRAGMA data_version` on `global_config` and invalidates popup/stat caches
    /// immediately whenever an external connection (such as offline `pokerdesk.dll`) commits edits.
    pub fn sync_external_config_changes(&self) {
        let ver_opt = if let Ok(cfg) = self.global_config.lock() {
            cfg.data_version().ok()
        } else {
            None
        };
        if let Some(ver) = ver_opt {
            let prev = self.last_config_data_version.load(Ordering::Acquire);
            if prev != ver {
                self.invalidate_popup_caches();
                let _ = self.last_config_data_version.compare_exchange(
                    prev,
                    ver,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
    }

    pub fn build_registry_with_custom_stats(&self) -> StatRegistry {
        self.build_registry_with_custom_stats_inner(true)
    }

    fn build_registry_with_custom_stats_inner(&self, resolve_h2n: bool) -> StatRegistry {
        self.sync_external_config_changes();
        let mut reg = (*self.default_registry).clone();
        let mut has_custom_h2n_hint = false;
        if let Ok(cfg) = self.global_config.lock() {
            if let Ok(customs) = cfg.list_custom_stats(None) {
                has_custom_h2n_hint = resolve_h2n
                    && customs.iter().any(|rec| {
                        let s = rec.spec_json.as_bytes();
                        s.windows(3).any(|w| w.eq_ignore_ascii_case(b"h2n"))
                    });
                let triples: Vec<(&str, &str, &str)> = customs
                    .iter()
                    .map(|rec| (rec.stat_id.as_str(), rec.category.as_str(), rec.spec_json.as_str()))
                    .collect();
                pd_stats::compile_custom_stats_two_pass_with_groups(&mut reg, &triples);
            }
        }
        if has_custom_h2n_hint {
            let mut missing_h2n: Vec<String> = Vec::new();
            let mut seen_missing: HashSet<String> = HashSet::new();
            for sid in reg.all_ids() {
                if let Some(pd_stats::StatDef::Expression(ex)) = reg.get(sid) {
                    if let Ok(deps) = ex.referenced_stat_ids() {
                        for dep in deps {
                            if reg.get(&dep).is_none() && looks_like_h2n_stat_id(&dep) {
                                let k = dep.to_ascii_lowercase();
                                if seen_missing.insert(k) {
                                    missing_h2n.push(dep);
                                }
                            }
                        }
                    }
                }
            }
            if !missing_h2n.is_empty() {
                self.resolve_h2n_refs_in_registry(&mut reg, missing_h2n);
            }
        }
        reg
    }

    /// Resolves referenced `h2n_*` stat definitions into `reg` using targeted dependency copying.
    pub fn resolve_h2n_refs_in_registry<I>(&self, reg: &mut StatRegistry, stat_ids: I)
    where
        I: IntoIterator<Item = String>,
    {
        let mut copied: HashSet<String> = HashSet::new();
        for dep in stat_ids {
            if !looks_like_h2n_stat_id(&dep) {
                continue;
            }
            let needs_fill = match reg.get(&dep) {
                None => true,
                Some(pd_stats::StatDef::Plain(p)) => p.group == "h2n3_missing",
                Some(pd_stats::StatDef::Expression(_)) => false,
            };
            if !needs_fill {
                continue;
            }
            if let Ok(Some(cached)) = self.find_popup_for_stat(&dep) {
                copy_stat_tree_into(&cached.registry, reg, &dep, &mut copied);
            }
        }
    }

    /// Resolves any `h2n_*` stat tokens referenced in an unsaved formula expression into `reg`.
    pub fn resolve_h2n_refs_for_formula(&self, reg: &mut StatRegistry, formula: &str) {
        if !formula.as_bytes().windows(3).any(|w| w.eq_ignore_ascii_case(b"h2n")) {
            return;
        }
        let Ok(def) = pd_stats::ExpressionStatDef::parse("_preview_tmp", formula) else {
            return;
        };
        if let Ok(deps) = def.referenced_stat_ids() {
            self.resolve_h2n_refs_in_registry(reg, deps);
        }
    }

    fn compile_cached_popup_record(&self, rec: PopupRecord) -> ApiResult<Arc<CachedPopup>> {
        self.compile_cached_popup_record_with_cache(rec, true)
    }

    fn compile_cached_popup_record_with_cache(
        &self,
        mut rec: PopupRecord,
        insert_into_lru: bool,
    ) -> ApiResult<Arc<CachedPopup>> {
        let start_epoch = self.cache_epoch.load(Ordering::Acquire);
        let key = (rec.popup_id, rec.updated_at);
        if let Ok(cache) = self.popup_cache.lock() {
            if let Some(hit) = cache.get(&key) {
                return Ok(hit.clone());
            }
        }

        let mut popup: ImportedPopup = serde_json::from_str(&rec.layout_json)?;
        sanitize_imported_popup(&mut popup);

        // Seamless one-time auto-upgrade for H2N3 popups imported before layout_version v2
        // (fixes per-side `border_thickness` and nested popup background inheritance without
        // forcing the user to manually click Re-import after updating Hand2Note 5).
        if rec.source.eq_ignore_ascii_case("h2n3")
            && popup.layout_version < pd_h2n::CURRENT_POPUP_LAYOUT_VERSION
        {
            if let Some(cfg_dir) = self.effective_h2n_config_dir_opt().filter(|d| d.is_dir()) {
                if let Ok(catalog) = crate::handlers_players::get_or_scan_h2n_catalog(self, &cfg_dir)
                {
                    // Exact match ONLY (by numeric source_id or exact profile name — NEVER fuzzy substring!)
                    let exact_query: Option<String> = if popup.is_hud {
                        popup
                            .source_id
                            .filter(|id| catalog.huds_by_id.contains_key(id))
                            .map(|id| id.to_string())
                            .or_else(|| {
                                let name_low = popup.name.trim().to_lowercase();
                                catalog
                                    .huds
                                    .iter()
                                    .find(|e| e.profile.header.name.trim().to_lowercase() == name_low)
                                    .map(|e| e.profile.header.id.to_string())
                            })
                    } else {
                        popup
                            .source_id
                            .filter(|id| catalog.popups_by_id.contains_key(id))
                            .map(|id| id.to_string())
                            .or_else(|| {
                                let name_low = popup.name.trim().to_lowercase();
                                catalog
                                    .popups
                                    .iter()
                                    .find(|e| e.profile.header.name.trim().to_lowercase() == name_low)
                                    .map(|e| e.profile.header.id.to_string())
                            })
                    };
                    let reimported = exact_query.and_then(|qid| {
                        if popup.is_hud {
                            pd_h2n::import_hud_from_config(&catalog, &qid).ok()
                        } else {
                            pd_h2n::import_popup_from_config(&catalog, &qid).ok()
                        }
                    });
                    if let Some(mut upgraded) = reimported {
                        sanitize_imported_popup(&mut upgraded);
                        if let Ok(new_json) = serde_json::to_string(&upgraded) {
                            let stored_name = strip_nul(&rec.name);
                            if let Ok(mut cfg) = self.global_config.lock() {
                                if let Ok(updated_rec) = cfg.upsert_popup(
                                    &stored_name,
                                    &rec.source,
                                    &new_json,
                                    &rec.theme_json,
                                ) {
                                    rec.updated_at = updated_rec.updated_at;
                                }
                            }
                            popup = upgraded;
                            if let Ok(mut mcache) = self.popup_meta_cache.lock() {
                                mcache.clear();
                            }
                        }
                    }
                }
            }
        }

        let has_h2n_stats = !popup.filters.is_empty() || !popup.expressions.is_empty();
        let compiled_h2n = if has_h2n_stats {
            Some(compile_h2n_popup(&popup))
        } else {
            None
        };

        let mut registry = self.build_registry_with_custom_stats_inner(false);
        if let Some(ref bundle) = compiled_h2n {
            for sid in bundle.registry.all_ids() {
                if let Some(def) = bundle.registry.get(sid) {
                    match def {
                        pd_stats::StatDef::Plain(p) => {
                            if p.group == "h2n3_missing" && registry.get(&p.id).is_some() {
                                continue;
                            }
                            registry.register_plain(p.clone());
                        }
                        pd_stats::StatDef::Expression(e) => {
                            registry.register_expression(e.clone());
                        }
                    }
                }
            }
        }

        let final_key = (rec.popup_id, rec.updated_at);
        let cached = Arc::new(CachedPopup {
            popup_id: rec.popup_id,
            updated_at: rec.updated_at,
            name: strip_nul(&rec.name),
            source: rec.source,
            popup,
            theme_json: strip_nul(&rec.theme_json),
            compiled_h2n,
            registry,
        });

        if insert_into_lru && self.cache_epoch.load(Ordering::Acquire) == start_epoch {
            if let Ok(mut cache) = self.popup_cache.lock() {
                cache.retain(|&(pid, _), _| pid != final_key.0);
                while !cache.contains_key(&final_key) && cache.len() >= POPUP_CACHE_CAP {
                    let Some(evict_key) = cache.keys().min_by_key(|k| (k.1, k.0)).copied() else {
                        break;
                    };
                    cache.remove(&evict_key);
                }
                cache.insert(final_key, cached.clone());
            }
        }
        Ok(cached)
    }

    /// Loads & compiles a popup without inserting/evicting slots in the bounded `popup_cache` LRU.
    pub fn load_popup_without_eviction(&self, popup_id: i64) -> ApiResult<Arc<CachedPopup>> {
        self.sync_external_config_changes();
        let updated_at = {
            let cfg = self
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.get_popup_updated_at(popup_id)?
        };
        let updated_at =
            updated_at.ok_or_else(|| ApiError::not_found(format!("popup {popup_id} not found")))?;
        if let Ok(cache) = self.popup_cache.lock() {
            if let Some(hit) = cache.get(&(popup_id, updated_at)) {
                return Ok(hit.clone());
            }
        }
        let (rec, upgraded) = {
            let mut cfg = self
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            let rec = cfg
                .get_popup(popup_id)?
                .ok_or_else(|| ApiError::not_found(format!("popup {popup_id} not found")))?;
            crate::handlers_popups::maybe_upgrade_legacy_starter_popup_record(&mut cfg, rec)?
        };
        if upgraded {
            self.invalidate_popup_caches();
        }
        self.compile_cached_popup_record_with_cache(rec, false)
    }

    /// Loads & compiles a popup from shared `GlobalConfigStore` (fast timestamp-only cache hit!).
    pub fn load_cached_popup(&self, popup_id: i64) -> ApiResult<Arc<CachedPopup>> {
        self.sync_external_config_changes();
        // Fast path: check `updated_at` (8 bytes) before reading & decompressing 12+ MB `layout_json_zst`!
        let updated_at = {
            let cfg = self
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.get_popup_updated_at(popup_id)?
        };
        let updated_at =
            updated_at.ok_or_else(|| ApiError::not_found(format!("popup {popup_id} not found")))?;
        if let Ok(cache) = self.popup_cache.lock() {
            if let Some(hit) = cache.get(&(popup_id, updated_at)) {
                return Ok(hit.clone());
            }
        }
        let (rec, upgraded) = {
            let mut cfg = self
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            let rec = cfg
                .get_popup(popup_id)?
                .ok_or_else(|| ApiError::not_found(format!("popup {popup_id} not found")))?;
            crate::handlers_popups::maybe_upgrade_legacy_starter_popup_record(&mut cfg, rec)?
        };
        if upgraded {
            self.invalidate_popup_caches();
        }
        self.compile_cached_popup_record(rec)
    }

    /// Finds the popup owning an H2N3 stat ID without evicting `popup_cache` slots and caches hits/misses per epoch.
    pub fn find_popup_for_stat(&self, raw_stat_id: &str) -> ApiResult<Option<Arc<CachedPopup>>> {
        self.sync_external_config_changes();
        if !looks_like_h2n_stat_id(raw_stat_id) {
            return Ok(None);
        }
        let start_epoch = self.cache_epoch.load(Ordering::Acquire);
        let key_low = raw_stat_id.trim().to_ascii_lowercase();
        let has_real_stat = |cached: &CachedPopup| -> bool {
            let Some(rid) = resolve_stat_id_in_registry(&cached.registry, raw_stat_id) else {
                return false;
            };
            !matches!(
                cached.registry.get(&rid),
                Some(pd_stats::StatDef::Plain(p)) if p.group == "h2n3_missing"
            )
        };

        // 0. Check epoch-bound H2N owner lookup cache (handles negative hits in O(1)).
        if let Ok(hc) = self.h2n_stat_owner_cache.lock() {
            if let Some(cached_owner) = hc.get(&key_low).copied() {
                drop(hc);
                match cached_owner {
                    None => return Ok(None),
                    Some(owner_pid) => {
                        if let Ok(cached) = self.load_popup_without_eviction(owner_pid) {
                            if has_real_stat(&cached) {
                                return Ok(Some(cached));
                            }
                        }
                    }
                }
            }
        }

        // 1. Check already-compiled hot cache first (O(C) without any DB/decompression work!)
        let mut checked_pids: HashSet<i64> = HashSet::new();
        let cached_snapshot: Vec<Arc<CachedPopup>> = if let Ok(cache) = self.popup_cache.lock() {
            cache.values().cloned().collect()
        } else {
            Vec::new()
        };
        for cached in cached_snapshot {
            checked_pids.insert(cached.popup_id);
            if has_real_stat(&cached) {
                if self.cache_epoch.load(Ordering::Acquire) == start_epoch {
                    if let Ok(mut hc) = self.h2n_stat_owner_cache.lock() {
                        hc.insert(key_low, Some(cached.popup_id));
                    }
                }
                return Ok(Some(cached));
            }
        }

        // 2. Scan stored popups in GlobalConfigStore without evicting hot `popup_cache` entries.
        let summaries = {
            let cfg = self
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            cfg.list_popup_summaries()?
        };
        for s in summaries {
            if checked_pids.contains(&s.popup_id) {
                continue;
            }
            let Ok(cached) = self.load_popup_without_eviction(s.popup_id) else {
                continue;
            };
            if has_real_stat(&cached) {
                if self.cache_epoch.load(Ordering::Acquire) == start_epoch {
                    if let Ok(mut hc) = self.h2n_stat_owner_cache.lock() {
                        hc.insert(key_low, Some(cached.popup_id));
                    }
                }
                return Ok(Some(cached));
            }
        }
        if self.cache_epoch.load(Ordering::Acquire) == start_epoch {
            if let Ok(mut hc) = self.h2n_stat_owner_cache.lock() {
                hc.insert(key_low, None);
            }
        }
        Ok(None)
    }
}

/// Copies `stat_id` and its transitive dependencies from `src` into `dst`, skipping `h2n3_missing` stubs.
pub fn copy_stat_tree_into(
    src: &StatRegistry,
    dst: &mut StatRegistry,
    stat_id: &str,
    visited: &mut HashSet<String>,
) {
    let Some(resolved_id) = crate::handlers_stats::resolve_stat_id_in_registry(src, stat_id) else {
        return;
    };
    let key = resolved_id.to_ascii_lowercase();
    if !visited.insert(key) {
        return;
    }
    let Some(def) = src.get(&resolved_id) else {
        return;
    };
    match def {
        pd_stats::StatDef::Plain(p) => {
            if p.group == "h2n3_missing" {
                return;
            }
            let should_insert = match dst.get(&p.id) {
                None => true,
                Some(pd_stats::StatDef::Plain(existing)) => existing.group == "h2n3_missing",
                Some(pd_stats::StatDef::Expression(_)) => false,
            };
            if should_insert {
                dst.register_plain(p.clone());
            }
        }
        pd_stats::StatDef::Expression(ex) => {
            if let Ok(deps) = ex.referenced_stat_ids() {
                for dep in deps {
                    copy_stat_tree_into(src, dst, &dep, visited);
                }
            }
            let should_insert = match dst.get(&ex.id) {
                None => true,
                Some(pd_stats::StatDef::Plain(existing)) => existing.group == "h2n3_missing",
                Some(pd_stats::StatDef::Expression(_)) => false,
            };
            if should_insert {
                dst.register_expression(ex.clone());
            }
        }
    }
}

// ============================================================================
// Background Non-Blocking Compaction Job Registry
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompactJobStatusDto {
    pub job_id: String,
    pub db_path: String,
    pub db_name: String,
    /// `"running" | "done" | "cancelled" | "error"`
    pub status: String,
    /// `"repacking" | "flushing" | "indexing" | "cleanup" | "done" | "cancelled" | "error"`
    pub phase: String,
    pub segments_done: usize,
    pub segments_total: usize,
    pub segments_after: usize,
    pub hands_done: u64,
    pub hands_total: u64,
    pub hands_kept: u64,
    pub hands_purged: u64,
    pub overlays_kept: u64,
    pub overlays_purged: u64,
    pub cleanup_done: usize,
    pub cleanup_total: usize,
    pub disk_bytes_before: u64,
    pub disk_bytes_after: u64,
    pub elapsed_sec: f64,
    pub hands_per_sec: f64,
    pub eta_sec: Option<f64>,
    pub error: Option<String>,
}

pub struct CompactJobHandle {
    pub job_id: String,
    pub started_at: Instant,
    pub cancel: Arc<AtomicBool>,
    state: Mutex<CompactJobStatusDto>,
}

impl CompactJobHandle {
    pub fn snapshot(&self) -> CompactJobStatusDto {
        let mut dto = self.state.lock().unwrap().clone();
        if dto.status == "running" {
            let elapsed = self.started_at.elapsed().as_secs_f64();
            dto.elapsed_sec = elapsed;
            if elapsed > 0.05 && dto.hands_done > 0 {
                dto.hands_per_sec = dto.hands_done as f64 / elapsed;
                if dto.hands_total > dto.hands_done && dto.hands_per_sec > 1.0 {
                    dto.eta_sec =
                        Some((dto.hands_total - dto.hands_done) as f64 / dto.hands_per_sec);
                } else {
                    dto.eta_sec = Some(0.0);
                }
            }
        }
        dto
    }

    pub fn update<F: FnOnce(&mut CompactJobStatusDto)>(&self, f: F) {
        if let Ok(mut g) = self.state.lock() {
            f(&mut g);
            if g.status == "running" {
                let elapsed = self.started_at.elapsed().as_secs_f64();
                g.elapsed_sec = elapsed;
                if elapsed > 0.05 && g.hands_done > 0 {
                    g.hands_per_sec = g.hands_done as f64 / elapsed;
                    if g.hands_total > g.hands_done && g.hands_per_sec > 1.0 {
                        g.eta_sec =
                            Some((g.hands_total - g.hands_done) as f64 / g.hands_per_sec);
                    } else {
                        g.eta_sec = Some(0.0);
                    }
                }
            }
        }
    }
}

pub struct CompactJobManager {
    seq: AtomicU64,
    jobs: RwLock<HashMap<String, Arc<CompactJobHandle>>>,
    order: Mutex<VecDeque<String>>,
}

impl Default for CompactJobManager {
    fn default() -> Self {
        Self::new()
    }
}

impl CompactJobManager {
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            jobs: RwLock::new(HashMap::new()),
            order: Mutex::new(VecDeque::new()),
        }
    }

    pub fn create_job(
        &self,
        db_path: String,
        db_name: String,
        segments_total: usize,
        hands_total: u64,
        disk_bytes_before: u64,
    ) -> Arc<CompactJobHandle> {
        let id_num = self.seq.fetch_add(1, Ordering::Relaxed);
        let job_id = format!("cmp-{id_num}");
        let dto = CompactJobStatusDto {
            job_id: job_id.clone(),
            db_path,
            db_name,
            status: "running".to_string(),
            phase: "repacking".to_string(),
            segments_done: 0,
            segments_total,
            segments_after: 0,
            hands_done: 0,
            hands_total,
            hands_kept: 0,
            hands_purged: 0,
            overlays_kept: 0,
            overlays_purged: 0,
            cleanup_done: 0,
            cleanup_total: 0,
            disk_bytes_before,
            disk_bytes_after: disk_bytes_before,
            elapsed_sec: 0.0,
            hands_per_sec: 0.0,
            eta_sec: None,
            error: None,
        };
        let handle = Arc::new(CompactJobHandle {
            job_id: job_id.clone(),
            started_at: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            state: Mutex::new(dto),
        });
        if let Ok(mut map) = self.jobs.write() {
            map.insert(job_id.clone(), Arc::clone(&handle));
        }
        if let Ok(mut ord) = self.order.lock() {
            ord.push_front(job_id);
            while ord.len() > 20 {
                if let Some(old_id) = ord.pop_back() {
                    if let Ok(mut map) = self.jobs.write() {
                        map.remove(&old_id);
                    }
                }
            }
        }
        handle
    }

    pub fn get(&self, job_id: &str) -> Option<Arc<CompactJobHandle>> {
        self.jobs.read().ok()?.get(job_id).cloned()
    }

    pub fn list(&self) -> Vec<CompactJobStatusDto> {
        let ids: Vec<String> = self
            .order
            .lock()
            .ok()
            .map(|o| o.iter().cloned().collect())
            .unwrap_or_default();
        let Ok(map) = self.jobs.read() else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| map.get(id).map(|h| h.snapshot()))
            .collect()
    }

    pub fn cancel_all(&self) {
        if let Ok(map) = self.jobs.read() {
            for h in map.values() {
                h.cancel.store(true, Ordering::Release);
            }
        }
    }

    pub fn running_db_paths(&self) -> Vec<PathBuf> {
        let Ok(map) = self.jobs.read() else {
            return Vec::new();
        };
        map.values()
            .filter_map(|h| {
                let snap = h.snapshot();
                if snap.status == "running" {
                    Some(AppState::normalize_db_path(Path::new(&snap.db_path)))
                } else {
                    None
                }
            })
            .collect()
    }
}

// ============================================================================
// Background Non-Blocking Streaming Hand Export Job Registry
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportJobStatusDto {
    pub job_id: String,
    /// `"running" | "done" | "cancelled" | "error"`
    pub status: String,
    /// `"preparing" | "writing" | "finalizing" | "done" | "cancelled" | "error"`
    pub phase: String,
    pub total_matched: u64,
    pub exported: u64,
    pub skipped: u64,
    pub bytes_written: u64,
    pub files_written: u32,
    pub output_path: String,
    pub elapsed_sec: f64,
    pub hands_per_sec: f64,
    pub error: Option<String>,
}

pub struct ExportJobHandle {
    pub job_id: String,
    pub started_at: Instant,
    pub cancel: Arc<AtomicBool>,
    pub db_path: Option<PathBuf>,
    state: Mutex<ExportJobStatusDto>,
}

impl ExportJobHandle {
    pub fn snapshot(&self) -> ExportJobStatusDto {
        let mut dto = self.state.lock().unwrap().clone();
        if dto.status == "running" {
            let elapsed = self.started_at.elapsed().as_secs_f64();
            dto.elapsed_sec = elapsed;
            if elapsed > 0.05 && dto.exported > 0 {
                dto.hands_per_sec = dto.exported as f64 / elapsed;
            }
        }
        dto
    }

    pub fn update<F: FnOnce(&mut ExportJobStatusDto)>(&self, f: F) {
        if let Ok(mut g) = self.state.lock() {
            f(&mut g);
            if g.status == "running" {
                let elapsed = self.started_at.elapsed().as_secs_f64();
                g.elapsed_sec = elapsed;
                if elapsed > 0.05 && g.exported > 0 {
                    g.hands_per_sec = g.exported as f64 / elapsed;
                }
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

pub struct ExportJobManager {
    seq: AtomicU64,
    jobs: RwLock<HashMap<String, Arc<ExportJobHandle>>>,
    order: Mutex<VecDeque<String>>,
}

impl Default for ExportJobManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ExportJobManager {
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            jobs: RwLock::new(HashMap::new()),
            order: Mutex::new(VecDeque::new()),
        }
    }

    pub fn create_job(
        &self,
        total_matched: u64,
        output_path: String,
        db_path: Option<PathBuf>,
    ) -> Arc<ExportJobHandle> {
        let id_num = self.seq.fetch_add(1, Ordering::Relaxed);
        let job_id = format!("exp-{id_num}");
        let dto = ExportJobStatusDto {
            job_id: job_id.clone(),
            status: "running".to_string(),
            phase: "preparing".to_string(),
            total_matched,
            exported: 0,
            skipped: 0,
            bytes_written: 0,
            files_written: 0,
            output_path,
            elapsed_sec: 0.0,
            hands_per_sec: 0.0,
            error: None,
        };
        let handle = Arc::new(ExportJobHandle {
            job_id: job_id.clone(),
            started_at: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            db_path,
            state: Mutex::new(dto),
        });
        if let Ok(mut map) = self.jobs.write() {
            map.insert(job_id.clone(), Arc::clone(&handle));
        }
        if let Ok(mut ord) = self.order.lock() {
            ord.push_front(job_id);
            while ord.len() > 20 {
                if let Some(old_id) = ord.pop_back() {
                    if let Ok(mut map) = self.jobs.write() {
                        map.remove(&old_id);
                    }
                }
            }
        }
        handle
    }

    pub fn get(&self, job_id: &str) -> Option<Arc<ExportJobHandle>> {
        self.jobs.read().ok()?.get(job_id).cloned()
    }

    pub fn cancel_all(&self) {
        if let Ok(map) = self.jobs.read() {
            for h in map.values() {
                h.cancel.store(true, Ordering::Release);
            }
        }
    }

    pub fn running_db_paths(&self) -> Vec<PathBuf> {
        let Ok(map) = self.jobs.read() else {
            return Vec::new();
        };
        map.values()
            .filter_map(|h| {
                let snap = h.snapshot();
                if snap.status == "running" {
                    h.db_path.as_ref().map(|p| AppState::normalize_db_path(p))
                } else {
                    None
                }
            })
            .collect()
    }
}

fn purge_trash_dir_parallel(trash_dir: &Path) {
    let seg_root = trash_dir.join("segments");
    if let Ok(rd) = std::fs::read_dir(&seg_root) {
        let seg_paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        if !seg_paths.is_empty() {
            let workers = 4usize.min(seg_paths.len());
            let next = std::sync::atomic::AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        let Some(p) = seg_paths.get(idx) else {
                            break;
                        };
                        if p.is_dir() {
                            let _ = std::fs::remove_dir_all(p);
                        } else {
                            let _ = std::fs::remove_file(p);
                        }
                    });
                }
            });
        }
    }
    for attempt in 0..4u32 {
        match std::fs::remove_dir_all(trash_dir) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) if attempt < 3 => std::thread::sleep(Duration::from_millis(80)),
            Err(_) => break,
        }
    }
}

fn cleanup_orphaned_deleting_dirs(parent_dirs: &[PathBuf]) {
    let my_pid = std::process::id();
    let cutoff = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(60))
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    for dir in parent_dirs {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            let Some((_, tail)) = name_s.split_once(".pddb.deleting.") else {
                continue;
            };
            if !name_s.starts_with('.') {
                continue;
            }
            let owner_pid: Option<u32> = tail.split('.').next().and_then(|s| s.parse().ok());
            if owner_pid == Some(my_pid) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if modified < cutoff && meta.is_dir() {
                purge_trash_dir_parallel(&entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_and_join_background_workers_by_waits_for_active_db_writers() {
        let dir = std::env::temp_dir().join(format!("pd_state_writers_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("writers.pddb");

        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();

        let guard = state.try_acquire_import_lock(&db_path).unwrap();
        let st_bg = Arc::clone(&state);
        assert!(
            !state.cancel_and_join_background_workers_by(Instant::now() + Duration::from_millis(40)),
            "must return false while an active DB writer guard is still held past deadline"
        );
        assert!(
            state.try_acquire_import_lock(&dir.join("other.pddb")).is_err(),
            "try_acquire_import_lock must reject new writers after signal_shutdown"
        );

        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            drop(guard);
        });
        assert!(
            st_bg.cancel_and_join_background_workers_by(Instant::now() + Duration::from_millis(500)),
            "must wake early and return true once active DB writer drops before deadline"
        );
        let _ = releaser.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_active_db_clears_opening_db_on_success_and_error() {
        let dir = std::env::temp_dir().join(format!("pd_state_open_prog_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db_a = dir.join("a.pddb");
        let db_b = dir.join("b.pddb");
        let db_missing = dir.join("missing.pddb");
        {
            let _ = pd_storage::Database::open_or_create(&db_b).unwrap();
        }

        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: Some(db_a.clone()),
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();

        let (switched_path, _) = state.set_active_db(&db_b).unwrap();
        let expected_b = AppState::normalize_db_path(&db_b);
        assert!(
            AppState::same_db_path(&switched_path, &expected_b),
            "expected switched_path={} to match normalized db_b={}",
            switched_path.display(),
            expected_b.display()
        );
        assert!(
            state.opening_db.lock().unwrap().is_none(),
            "opening_db must be cleared after successful set_active_db"
        );

        let err_res = state.set_active_db(&db_missing);
        assert!(err_res.is_err());
        assert!(
            state.opening_db.lock().unwrap().is_none(),
            "opening_db must be cleared after failed set_active_db"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
