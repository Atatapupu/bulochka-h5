use crate::dto::{db_display_name, game_type_str, strip_windows_unc_prefix_str};
use crate::error::{ApiError, ApiResult};
use crate::importer::{
    clamp_import_threads, dir_size_bytes, stream_process_paths_with_dedup_and_rename_in_dir,
    ChunkFlushStats, DbImportTmpGuard, ImportJobStatusDto, ImportLiveObserver,
};
use crate::state::{AppState, SETTING_ANTIFRAUD_PROFILES_DIR};
use axum::extract::{Path as AxumPath, Query, State};
use axum::Json;
use pd_model::{GameFormat, GameType};
use pd_storage::{Database, IngestOptions, LightweightDbSummary, SETTING_DB_SUMMARIES_CACHE};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

// ============================================================================
// Health
// ============================================================================

#[derive(Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub version: &'static str,
    pub offline_edition: bool,
    pub active_db_path: Option<String>,
    pub active_db_hands: u64,
    #[serde(default)]
    pub active_db_uuid: Option<String>,
    pub active_db_snapshot_sig: Option<String>,
    pub uptime_secs: u64,
    pub opening_db_path: Option<String>,
    pub opening_segments_done: usize,
    pub opening_segments_total: usize,
    pub opening_db_error: Option<String>,
    pub agent_guide_path: Option<String>,
    pub python_sdk_dir: Option<String>,
    pub dll_path: Option<String>,
}

pub async fn health(State(state): State<Arc<AppState>>) -> ApiResult<Json<HealthResponse>> {
    let uptime_secs = state.started_at.elapsed().as_secs();
    let active = state.active_db().ok();
    let (active_db_path, active_db_hands, active_db_uuid, active_db_snapshot_sig) = match active {
        Some((p, db_arc)) => {
            let p_cl = p.clone();
            let st_cl = state.clone();
            let (hands, uuid, sig) = tokio::task::spawn_blocking(move || {
                // Non-blocking try_read + O(S) header sum (zero SQLite, zero FS walk) so /api/health
                // ALWAYS responds in < 1 ms and never flashes `0` during a brief write lock!
                if let Ok(db) = db_arc.try_read() {
                    let h = db.fast_live_hand_count();
                    let u = db.db_uuid().to_string();
                    let s = st_cl
                        .get_cached_db_sig(&p_cl)
                        .unwrap_or_else(|| db.db_snapshot_sig());
                    st_cl.update_cached_db_meta(&p_cl, h, Some(s.clone()));
                    (h, Some(u), Some(s))
                } else {
                    (
                        st_cl.get_cached_db_hands(&p_cl),
                        None,
                        st_cl.get_cached_db_sig(&p_cl),
                    )
                }
            })
            .await
            .unwrap_or((0, None, None));
            (
                Some(strip_windows_unc_prefix_str(&p.display().to_string())),
                hands,
                uuid,
                sig,
            )
        }
        None => (None, 0, None, None),
    };

    let (opening_db_path, opening_segments_done, opening_segments_total, opening_db_error) = state
        .opening_db
        .lock()
        .ok()
        .and_then(|g| {
            g.as_ref().map(|st| {
                (
                    Some(strip_windows_unc_prefix_str(&st.path.display().to_string())),
                    st.progress.segments_done.load(Ordering::Relaxed),
                    st.progress.segments_total.load(Ordering::Relaxed),
                    st.error.clone(),
                )
            })
        })
        .unwrap_or((None, 0, 0, None));

    let agent_guide_path = state
        .resolve_agent_guide_path()
        .map(|p| strip_windows_unc_prefix_str(&p.display().to_string()));
    let python_sdk_dir = state
        .resolve_python_sdk_dir()
        .map(|p| strip_windows_unc_prefix_str(&p.display().to_string()));
    let dll_path = state
        .resolve_dll_path()
        .map(|p| strip_windows_unc_prefix_str(&p.display().to_string()));

    Ok(Json(HealthResponse {
        status: "ok",
        version: env!("H2N5_APP_VERSION"),
        offline_edition: !cfg!(feature = "cloud"),
        active_db_path,
        active_db_hands,
        active_db_uuid,
        active_db_snapshot_sig,
        uptime_secs,
        opening_db_path,
        opening_segments_done,
        opening_segments_total,
        opening_db_error,
        agent_guide_path,
        python_sdk_dir,
        dll_path,
    }))
}

// ============================================================================
// Databases
// ============================================================================

#[derive(Clone, Debug, Serialize)]
pub struct GameTypeCountDto {
    pub game_type: &'static str,
    pub count: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct GameFormatCountDto {
    pub game_format: &'static str,
    pub count: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct DatabaseInfoDto {
    pub name: String,
    pub path: String,
    pub is_active: bool,
    pub format_version: u32,
    pub active_segments: usize,
    pub total_hands: u64,
    pub tombstoned_hands: u64,
    pub total_events: u64,
    pub total_player_hands: u64,
    pub unique_players: u64,
    pub uploads_count: u64,
    pub tombstoned_uploads_count: u64,
    pub quarantined_hands: u64,
    pub card_overlays_live: u64,
    pub min_timestamp_utc: Option<i64>,
    pub max_timestamp_utc: Option<i64>,
    pub disk_bytes: u64,
    pub bytes_per_hand: Option<f64>,
    #[serde(default)]
    pub db_uuid: String,
    pub db_snapshot_sig: String,
    pub game_types: Vec<GameTypeCountDto>,
    pub game_formats: Vec<GameFormatCountDto>,
    pub summary_dirty: bool,
    #[serde(default)]
    pub ev_overlay_backfill_pending: bool,
    pub needs_formats_backfill: bool,
    #[serde(default)]
    pub summary_loading: bool,
}

fn count_db_game_types_and_formats(
    db: &Database,
) -> (Vec<GameTypeCountDto>, Vec<GameFormatCountDto>) {
    let tombstoned = db.tombstoned_uploads();
    let total_fast = db.fast_live_hand_count();
    // On large DBs (> 2M hands, up to 500M+ hands / 270 GB), NEVER linearly scan `hands.bin`
    // inside `GET /api/databases` — attribute mixed-mask segments in O(S) (< 2 ms) from headers!
    let allow_hand_scan = total_fast <= 2_000_000;
    let mut gt_counts = [0u64; 5];
    let mut fmt_counts = [0u64; 12];
    for seg in db.segments() {
        let hdr = seg.header();
        if hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
            continue;
        }
        let gmask = hdr.game_mask;
        let fmask = hdr.format_mask;
        let seg_clean = tombstoned.is_empty() || hdr.upload_id != 0;
        let fast_gt = seg_clean && gmask.count_ones() == 1;
        let fast_fmt = seg_clean && fmask.count_ones() == 1;
        if fast_gt {
            let gt_idx = GameType::from_u8(gmask.trailing_zeros() as u8) as usize;
            if gt_idx < gt_counts.len() {
                gt_counts[gt_idx] += hdr.n_hands;
            }
        }
        if fast_fmt {
            let fmt_idx = GameFormat::from_u8(fmask.trailing_zeros() as u8) as usize;
            if fmt_idx < fmt_counts.len() {
                fmt_counts[fmt_idx] += hdr.n_hands;
            }
        }
        if fast_gt && fast_fmt {
            continue;
        }
        if !allow_hand_scan {
            if !fast_gt && gmask != 0 {
                let bits = gmask.count_ones() as u64;
                let share = (hdr.n_hands / bits).max(1);
                for (i, slot) in gt_counts.iter_mut().enumerate() {
                    if (gmask & (1u32 << i)) != 0 {
                        *slot += share;
                    }
                }
            }
            if !fast_fmt && fmask != 0 {
                let bits = fmask.count_ones() as u64;
                let share = (hdr.n_hands / bits).max(1);
                for (i, slot) in fmt_counts.iter_mut().enumerate() {
                    if (fmask & (1u32 << i)) != 0 {
                        *slot += share;
                    }
                }
            }
            continue;
        }
        for h in seg.hands() {
            if !tombstoned.is_empty() && tombstoned.contains(&h.upload_id) {
                continue;
            }
            if !fast_gt {
                let gt = GameType::from_u8(h.game_type) as usize;
                if gt < gt_counts.len() {
                    gt_counts[gt] += 1;
                }
            }
            if !fast_fmt {
                let fm = GameFormat::from_u8(h.format) as usize;
                if fm < fmt_counts.len() {
                    fmt_counts[fm] += 1;
                }
            }
        }
    }
    let mut out_gt: Vec<GameTypeCountDto> = gt_counts
        .iter()
        .enumerate()
        .filter(|&(_, &c)| c > 0)
        .map(|(i, &count)| GameTypeCountDto {
            game_type: game_type_str(GameType::from_u8(i as u8)),
            count,
        })
        .collect();
    out_gt.sort_by(|a, b| b.count.cmp(&a.count));

    let mut out_fmt: Vec<GameFormatCountDto> = fmt_counts
        .iter()
        .enumerate()
        .filter(|&(_, &c)| c > 0)
        .map(|(i, &count)| GameFormatCountDto {
            game_format: crate::dto::game_format_str(GameFormat::from_u8(i as u8)),
            count,
        })
        .collect();
    out_fmt.sort_by(|a, b| b.count.cmp(&a.count));
    (out_gt, out_fmt)
}

fn summarize_db(db: &Database, path: &Path, is_active: bool) -> ApiResult<DatabaseInfoDto> {
    let s = db.stats_summary()?;
    let bytes_per_hand = if s.total_hands > 0 {
        Some(s.disk_bytes as f64 / s.total_hands as f64)
    } else {
        None
    };
    let (game_types, game_formats) = count_db_game_types_and_formats(db);
    Ok(DatabaseInfoDto {
        name: db_display_name(path),
        path: strip_windows_unc_prefix_str(&s.path),
        is_active,
        format_version: s.format_version,
        active_segments: s.active_segments,
        total_hands: s.total_hands,
        tombstoned_hands: s.tombstoned_hands,
        total_events: s.total_events,
        total_player_hands: s.total_player_hands,
        unique_players: s.unique_players,
        uploads_count: s.uploads_count,
        tombstoned_uploads_count: s.tombstoned_uploads_count,
        quarantined_hands: s.quarantined_hands,
        card_overlays_live: s.card_overlays_live,
        min_timestamp_utc: s.min_timestamp_utc,
        max_timestamp_utc: s.max_timestamp_utc,
        disk_bytes: s.disk_bytes,
        bytes_per_hand,
        db_uuid: db.db_uuid().to_string(),
        db_snapshot_sig: db.db_snapshot_sig(),
        game_types,
        game_formats,
        summary_dirty: db.is_summary_dirty(),
        ev_overlay_backfill_pending: db.has_ev_overlay_backfill_pending(),
        needs_formats_backfill: db.needs_formats_buyins_backfill(),
        summary_loading: false,
    })
}

fn db_path_key(p: &Path) -> String {
    let s = strip_windows_unc_prefix_str(&p.display().to_string());
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

fn db_dir_stamp(p: &Path) -> u64 {
    fn file_stamp(f: &Path) -> u64 {
        let Ok(md) = std::fs::metadata(f) else {
            return 0;
        };
        let len = md.len();
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() ^ (u64::from(d.subsec_nanos()) << 32))
            .unwrap_or(0);
        len.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ mtime
    }
    let wal_path = p.join("meta.sqlite-wal");
    let wal_stamp = match std::fs::metadata(&wal_path) {
        Ok(md) if md.len() > 0 => file_stamp(&wal_path),
        _ => 0,
    };
    file_stamp(&p.join("manifest.json"))
        ^ file_stamp(&p.join("meta.sqlite")).rotate_left(17)
        ^ wal_stamp.rotate_left(31)
}

fn summarize_lightweight_db(
    lw: LightweightDbSummary,
    path: &Path,
    is_active: bool,
) -> DatabaseInfoDto {
    let s = lw.stats;
    let bytes_per_hand = if s.total_hands > 0 {
        Some(s.disk_bytes as f64 / s.total_hands as f64)
    } else {
        None
    };
    let game_types = lw
        .game_type_counts
        .into_iter()
        .map(|(i, count)| GameTypeCountDto {
            game_type: game_type_str(GameType::from_u8(i)),
            count,
        })
        .collect();
    let game_formats = lw
        .game_format_counts
        .into_iter()
        .map(|(i, count)| GameFormatCountDto {
            game_format: crate::dto::game_format_str(GameFormat::from_u8(i)),
            count,
        })
        .collect();
    DatabaseInfoDto {
        name: db_display_name(path),
        path: strip_windows_unc_prefix_str(&s.path),
        is_active,
        format_version: s.format_version,
        active_segments: s.active_segments,
        total_hands: s.total_hands,
        tombstoned_hands: s.tombstoned_hands,
        total_events: s.total_events,
        total_player_hands: s.total_player_hands,
        unique_players: s.unique_players,
        uploads_count: s.uploads_count,
        tombstoned_uploads_count: s.tombstoned_uploads_count,
        quarantined_hands: s.quarantined_hands,
        card_overlays_live: s.card_overlays_live,
        min_timestamp_utc: s.min_timestamp_utc,
        max_timestamp_utc: s.max_timestamp_utc,
        disk_bytes: s.disk_bytes,
        bytes_per_hand,
        db_uuid: lw.db_uuid,
        db_snapshot_sig: lw.db_snapshot_sig,
        game_types,
        game_formats,
        summary_dirty: lw.summary_dirty,
        ev_overlay_backfill_pending: lw.ev_overlay_backfill_pending,
        needs_formats_backfill: lw.needs_formats_backfill,
        summary_loading: false,
    }
}

pub(crate) const DB_SUMMARY_CACHE_SCHEMA_V: u32 = 7;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PersistedDbSummaryEntry {
    pub stamp: u64,
    pub name: String,
    pub path: String,
    pub format_version: u32,
    pub active_segments: usize,
    pub total_hands: u64,
    pub tombstoned_hands: u64,
    pub total_events: u64,
    pub total_player_hands: u64,
    pub unique_players: u64,
    pub uploads_count: u64,
    pub tombstoned_uploads_count: u64,
    pub quarantined_hands: u64,
    pub card_overlays_live: u64,
    pub min_timestamp_utc: Option<i64>,
    pub max_timestamp_utc: Option<i64>,
    pub disk_bytes: u64,
    pub bytes_per_hand: Option<f64>,
    #[serde(default)]
    pub db_uuid: String,
    pub db_snapshot_sig: String,
    pub game_types: Vec<(String, u64)>,
    pub game_formats: Vec<(String, u64)>,
    #[serde(default)]
    pub summary_dirty: bool,
    #[serde(default)]
    pub ev_overlay_backfill_pending: bool,
    #[serde(default)]
    pub needs_formats_backfill: bool,
    #[serde(default)]
    pub schema_v: u32,
}

fn game_type_static_str(s: &str) -> &'static str {
    match s {
        "plo4" => "plo4",
        "plo5" => "plo5",
        "plo6" => "plo6",
        "short_deck" => "short_deck",
        _ => "nlh",
    }
}

fn game_format_static_str(s: &str) -> &'static str {
    match s {
        "mtt" => "mtt",
        "pko" => "pko",
        "mystery_bounty" | "mystery" => "mystery_bounty",
        "blast_spin" | "blast" | "spin" => "blast_spin",
        "sng" => "sng",
        "snap_zoom" | "snap" | "zoom" => "snap_zoom",
        "allin_or_fold" | "aof" => "allin_or_fold",
        "satellite" => "satellite",
        "flipout" => "flipout",
        "battle_royale" => "battle_royale",
        "rocket_dash" | "rocketdash" => "rocket_dash",
        _ => "cash",
    }
}

impl PersistedDbSummaryEntry {
    pub(crate) fn from_dto(stamp: u64, d: &DatabaseInfoDto) -> Self {
        Self {
            stamp,
            name: d.name.clone(),
            path: d.path.clone(),
            format_version: d.format_version,
            active_segments: d.active_segments,
            total_hands: d.total_hands,
            tombstoned_hands: d.tombstoned_hands,
            total_events: d.total_events,
            total_player_hands: d.total_player_hands,
            unique_players: d.unique_players,
            uploads_count: d.uploads_count,
            tombstoned_uploads_count: d.tombstoned_uploads_count,
            quarantined_hands: d.quarantined_hands,
            card_overlays_live: d.card_overlays_live,
            min_timestamp_utc: d.min_timestamp_utc,
            max_timestamp_utc: d.max_timestamp_utc,
            disk_bytes: d.disk_bytes,
            bytes_per_hand: d.bytes_per_hand,
            db_uuid: d.db_uuid.clone(),
            db_snapshot_sig: d.db_snapshot_sig.clone(),
            game_types: d
                .game_types
                .iter()
                .map(|g| (g.game_type.to_string(), g.count))
                .collect(),
            game_formats: d
                .game_formats
                .iter()
                .map(|f| (f.game_format.to_string(), f.count))
                .collect(),
            summary_dirty: d.summary_dirty,
            ev_overlay_backfill_pending: d.ev_overlay_backfill_pending,
            needs_formats_backfill: d.needs_formats_backfill,
            schema_v: DB_SUMMARY_CACHE_SCHEMA_V,
        }
    }

    pub(crate) fn to_dto(&self) -> DatabaseInfoDto {
        DatabaseInfoDto {
            name: self.name.clone(),
            path: self.path.clone(),
            is_active: false,
            format_version: self.format_version,
            active_segments: self.active_segments,
            total_hands: self.total_hands,
            tombstoned_hands: self.tombstoned_hands,
            total_events: self.total_events,
            total_player_hands: self.total_player_hands,
            unique_players: self.unique_players,
            uploads_count: self.uploads_count,
            tombstoned_uploads_count: self.tombstoned_uploads_count,
            quarantined_hands: self.quarantined_hands,
            card_overlays_live: self.card_overlays_live,
            min_timestamp_utc: self.min_timestamp_utc,
            max_timestamp_utc: self.max_timestamp_utc,
            disk_bytes: self.disk_bytes,
            bytes_per_hand: self.bytes_per_hand,
            db_uuid: self.db_uuid.clone(),
            db_snapshot_sig: self.db_snapshot_sig.clone(),
            game_types: self
                .game_types
                .iter()
                .map(|(gt, count)| GameTypeCountDto {
                    game_type: game_type_static_str(gt),
                    count: *count,
                })
                .collect(),
            game_formats: self
                .game_formats
                .iter()
                .map(|(gf, count)| GameFormatCountDto {
                    game_format: game_format_static_str(gf),
                    count: *count,
                })
                .collect(),
            summary_dirty: self.summary_dirty,
            ev_overlay_backfill_pending: self.ev_overlay_backfill_pending,
            needs_formats_backfill: self.needs_formats_backfill,
            summary_loading: false,
        }
    }
}

fn load_persisted_db_summaries(
    state: &AppState,
) -> std::collections::HashMap<String, PersistedDbSummaryEntry> {
    state
        .global_config
        .lock()
        .ok()
        .and_then(|cfg| cfg.get_setting(SETTING_DB_SUMMARIES_CACHE).ok().flatten())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn patch_persisted_db_summaries(
    state: &AppState,
    upserts: &[(String, PersistedDbSummaryEntry)],
    removals: &[String],
) {
    if upserts.is_empty() && removals.is_empty() {
        return;
    }
    if let Ok(mut cfg) = state.global_config.lock() {
        let mut map: std::collections::HashMap<String, PersistedDbSummaryEntry> = cfg
            .get_setting(SETTING_DB_SUMMARIES_CACHE)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        for k in removals {
            map.remove(k);
        }
        for (k, v) in upserts {
            map.insert(k.clone(), v.clone());
        }
        if let Ok(json) = serde_json::to_string(&map) {
            let _ = cfg.set_setting(SETTING_DB_SUMMARIES_CACHE, &json);
        }
    }
}

const INSTANT_SUMMARY_MAX_SEGMENTS: usize = 32;

fn make_manifest_stub_dto(
    p: &Path,
    meta: &pd_storage::ManifestQuickMeta,
    summary_loading: bool,
) -> DatabaseInfoDto {
    DatabaseInfoDto {
        name: db_display_name(p),
        path: strip_windows_unc_prefix_str(&p.display().to_string()),
        is_active: false,
        format_version: meta.format_version,
        active_segments: meta.active_segments,
        total_hands: 0,
        tombstoned_hands: 0,
        total_events: 0,
        total_player_hands: 0,
        unique_players: 0,
        uploads_count: 0,
        tombstoned_uploads_count: 0,
        quarantined_hands: 0,
        card_overlays_live: 0,
        min_timestamp_utc: None,
        max_timestamp_utc: None,
        disk_bytes: 0,
        bytes_per_hand: None,
        db_uuid: String::new(),
        db_snapshot_sig: String::new(),
        game_types: Vec::new(),
        game_formats: Vec::new(),
        summary_dirty: meta.summary_dirty,
        ev_overlay_backfill_pending: meta.ev_overlay_backfill_pending,
        needs_formats_backfill: false,
        summary_loading,
    }
}

struct InactiveRefreshItemGuard {
    state: Arc<AppState>,
    path: PathBuf,
}

impl Drop for InactiveRefreshItemGuard {
    fn drop(&mut self) {
        if let Ok(mut cur) = self.state.inactive_db_refresh_current.lock() {
            if cur
                .as_deref()
                .is_some_and(|c| AppState::same_db_path(c, &self.path))
            {
                *cur = None;
            }
        }
        let still_queued = self
            .state
            .inactive_db_refresh_queue
            .lock()
            .ok()
            .is_some_and(|q| q.iter().any(|p| AppState::same_db_path(p, &self.path)));
        if !still_queued {
            if let Ok(mut set) = self.state.inactive_db_refreshing.lock() {
                set.retain(|k| !AppState::same_db_path(k, &self.path));
            }
        }
    }
}

fn spawn_inactive_db_summary_refresh(state: Arc<AppState>, items: Vec<(PathBuf, u64)>) {
    if items.is_empty()
        || state.auto_import.shutdown.load(Ordering::Relaxed)
        || state.inactive_db_refresh_cancel.load(Ordering::Acquire)
    {
        return;
    }

    let need_spawn = {
        let Ok(mut q) = state.inactive_db_refresh_queue.lock() else {
            return;
        };
        let mut cur_opt = state
            .inactive_db_refresh_current
            .lock()
            .ok()
            .and_then(|c| c.clone());
        let mut set = match state.inactive_db_refreshing.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let mut enqueued_any = false;
        for (p, _stamp) in items {
            let norm = AppState::normalize_db_path(&p);
            if state.is_db_deleting_public(&norm)
                || state.is_db_already_open(&norm)
                || !norm.join("manifest.json").is_file()
            {
                continue;
            }
            if cur_opt
                .as_deref()
                .is_some_and(|c| AppState::same_db_path(c, &norm))
            {
                continue;
            }
            if q.iter().any(|existing| AppState::same_db_path(existing, &norm)) {
                continue;
            }
            if set.iter().any(|existing| AppState::same_db_path(existing, &norm)) {
                continue;
            }
            set.insert(norm.clone());
            q.push_back(norm);
            enqueued_any = true;
        }
        let _ = cur_opt.take();
        if !enqueued_any {
            false
        } else {
            !state
                .inactive_db_refresh_worker_running
                .swap(true, Ordering::AcqRel)
        }
    };

    if !need_spawn {
        return;
    }

    if let Ok(mut prev) = state.inactive_db_refresh_thread.lock() {
        if let Some(old) = prev.take() {
            if old.is_finished() {
                let _ = old.join();
            }
        }
    }

    let state_bg = Arc::clone(&state);
    match std::thread::Builder::new()
        .name("h2n5-db-meta".to_string())
        .spawn(move || loop {
            if state_bg.auto_import.shutdown.load(Ordering::Relaxed)
                || state_bg.inactive_db_refresh_cancel.load(Ordering::Acquire)
            {
                if let Ok(mut q) = state_bg.inactive_db_refresh_queue.lock() {
                    let drained: Vec<PathBuf> = q.drain(..).collect();
                    if let Ok(mut set) = state_bg.inactive_db_refreshing.lock() {
                        for p in &drained {
                            set.retain(|k| !AppState::same_db_path(k, p));
                        }
                    }
                    state_bg
                        .inactive_db_refresh_worker_running
                        .store(false, Ordering::Release);
                }
                break;
            }

            let next_p = {
                let Ok(mut q) = state_bg.inactive_db_refresh_queue.lock() else {
                    state_bg
                        .inactive_db_refresh_worker_running
                        .store(false, Ordering::Release);
                    break;
                };
                match q.pop_front() {
                    Some(p) => {
                        if let Ok(mut cur) = state_bg.inactive_db_refresh_current.lock() {
                            *cur = Some(p.clone());
                        }
                        p
                    }
                    None => {
                        if let Ok(mut cur) = state_bg.inactive_db_refresh_current.lock() {
                            *cur = None;
                        }
                        state_bg
                            .inactive_db_refresh_worker_running
                            .store(false, Ordering::Release);
                        break;
                    }
                }
            };

            let _item_guard = InactiveRefreshItemGuard {
                state: Arc::clone(&state_bg),
                path: next_p.clone(),
            };

            if state_bg.is_db_deleting_public(&next_p)
                || state_bg.is_db_already_open(&next_p)
                || !next_p.join("manifest.json").is_file()
            {
                continue;
            }

            let stamp_before = db_dir_stamp(&next_p);
            if state_bg.is_inactive_db_failed_cached(&next_p, stamp_before) {
                continue;
            }

            let lw = match Database::read_lightweight_summary(&next_p) {
                Ok(v) => v,
                Err(_) => {
                    state_bg.record_inactive_db_failed(&next_p, stamp_before);
                    continue;
                }
            };

            if state_bg.auto_import.shutdown.load(Ordering::Relaxed)
                || state_bg.inactive_db_refresh_cancel.load(Ordering::Acquire)
                || state_bg.is_db_deleting_public(&next_p)
                || state_bg.is_db_already_open(&next_p)
                || !next_p.join("manifest.json").is_file()
            {
                continue;
            }

            // TOCTOU guard: if the DB changed on disk while segments were being summarized,
            // do NOT cache an outdated summary under the new directory stamp!
            let stamp_after = db_dir_stamp(&next_p);
            if stamp_after != stamp_before {
                continue;
            }

            state_bg.clear_inactive_db_failed(&next_p);
            let dto = summarize_lightweight_db(lw, &next_p, false);
            state_bg.cache_inactive_db_summary(next_p.clone(), stamp_before, dto.clone());
            let key = db_path_key(&next_p);
            let entry = PersistedDbSummaryEntry::from_dto(stamp_before, &dto);
            patch_persisted_db_summaries(&state_bg, &[(key, entry)], &[]);
        }) {
        Ok(jh) => {
            if let Ok(mut slot) = state.inactive_db_refresh_thread.lock() {
                *slot = Some(jh);
            }
        }
        Err(_) => {
            state
                .inactive_db_refresh_worker_running
                .store(false, Ordering::Release);
            if let Ok(mut q) = state.inactive_db_refresh_queue.lock() {
                q.clear();
            }
            if let Ok(mut set) = state.inactive_db_refreshing.lock() {
                set.clear();
            }
        }
    }
}

#[derive(Serialize)]
pub struct ListDatabasesResponse {
    pub active_path: Option<String>,
    pub databases: Vec<DatabaseInfoDto>,
    #[serde(default)]
    pub summaries_refreshing: bool,
}

pub async fn list_databases(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ListDatabasesResponse>> {
    let (active_opt, open_list) = state.list_registered_dbs()?;
    let saved_recents = state.saved_recent_db_paths();
    let active_str = active_opt
        .as_ref()
        .map(|p| strip_windows_unc_prefix_str(&p.display().to_string()));
    let state_cl = state.clone();

    let (databases, stale_for_bg_refresh) =
        tokio::task::spawn_blocking(move || -> ApiResult<(Vec<DatabaseInfoDto>, Vec<(PathBuf, u64)>)> {
            let mut by_key: std::collections::HashMap<String, DatabaseInfoDto> =
                std::collections::HashMap::new();
            let persisted_cache = load_persisted_db_summaries(&state_cl);
            let mut persisted_upserts: Vec<(String, PersistedDbSummaryEntry)> = Vec::new();
            let mut stale_for_bg_refresh: Vec<(PathBuf, u64)> = Vec::new();

            // 1. Live open databases in memory
            for (p, db_arc) in open_list {
                let is_active = active_opt.as_ref().is_some_and(|a| a == &p);
                let db = db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                let dto = summarize_db(&db, &p, is_active)?;
                let key = db_path_key(&p);
                let stamp = db_dir_stamp(&p);
                if persisted_cache.get(&key).is_none_or(|e| {
                    e.schema_v != DB_SUMMARY_CACHE_SCHEMA_V
                        || e.stamp != stamp
                        || e.total_hands != dto.total_hands
                        || e.card_overlays_live != dto.card_overlays_live
                        || e.db_snapshot_sig != dto.db_snapshot_sig
                        || e.db_uuid != dto.db_uuid
                        || e.summary_dirty != dto.summary_dirty
                        || e.ev_overlay_backfill_pending != dto.ev_overlay_backfill_pending
                        || e.needs_formats_backfill != dto.needs_formats_backfill
                }) {
                    persisted_upserts
                        .push((key.clone(), PersistedDbSummaryEntry::from_dto(stamp, &dto)));
                }
                by_key.insert(key, dto);
            }

            // 2. Saved inactive databases from `config.sqlite::recent_dbs`:
            //    RAM cache -> persistent `config.sqlite` cache -> manifest-only fast upgrade / stale-while-revalidate!
            //    NEVER blocks HTTP startup walking 10,000+ segment directories on the request thread.
            for p in &saved_recents {
                let key = db_path_key(p);
                if by_key.contains_key(&key) {
                    continue;
                }
                if !p.join("manifest.json").is_file() {
                    continue;
                }
                let stamp = db_dir_stamp(p);
                let cached_ram = state_cl
                    .inactive_db_cache
                    .lock()
                    .ok()
                    .and_then(|c| c.get(p).filter(|(st, _)| *st == stamp).map(|(_, d)| d.clone()));
                if let Some(dto) = cached_ram {
                    by_key.insert(key, dto);
                    continue;
                }
                if let Some(entry) = persisted_cache
                    .get(&key)
                    .filter(|e| e.schema_v == DB_SUMMARY_CACHE_SCHEMA_V && e.stamp == stamp)
                {
                    let dto = entry.to_dto();
                    state_cl.cache_inactive_db_summary(p.clone(), stamp, dto.clone());
                    by_key.insert(key, dto);
                    continue;
                }
                if let Some(entry) = persisted_cache.get(&key).cloned() {
                    if entry.schema_v < DB_SUMMARY_CACHE_SCHEMA_V {
                        if let Ok(meta) = Database::peek_manifest_meta(p) {
                            let failed = state_cl.is_inactive_db_failed_cached(p, stamp);
                            if meta.active_segments <= INSTANT_SUMMARY_MAX_SEGMENTS && !failed {
                                if let Ok(lw) = Database::read_lightweight_summary(p) {
                                    let fresh_stamp = db_dir_stamp(p);
                                    let fresh_dto = summarize_lightweight_db(lw, p, false);
                                    if fresh_stamp == stamp {
                                        state_cl.cache_inactive_db_summary(
                                            p.clone(),
                                            fresh_stamp,
                                            fresh_dto.clone(),
                                        );
                                        persisted_upserts.push((
                                            key.clone(),
                                            PersistedDbSummaryEntry::from_dto(fresh_stamp, &fresh_dto),
                                        ));
                                    }
                                    by_key.insert(key, fresh_dto);
                                    continue;
                                }
                            }
                            let loading = !failed;
                            if loading {
                                stale_for_bg_refresh.push((p.clone(), stamp));
                            }
                            by_key.insert(key, make_manifest_stub_dto(p, &meta, loading));
                            continue;
                        }
                        // Unreadable/corrupt manifest under incompatible schema: fail closed without leaking stale v<4 fields.
                        let loading = !state_cl.is_inactive_db_failed_cached(p, stamp);
                        if loading {
                            stale_for_bg_refresh.push((p.clone(), stamp));
                        }
                        let zero_meta = pd_storage::ManifestQuickMeta {
                            format_version: entry.format_version,
                            active_segments: entry.active_segments,
                            summary_dirty: entry.summary_dirty,
                            ev_overlay_backfill_pending: entry.ev_overlay_backfill_pending,
                            header_backfill_version: 0,
                        };
                        by_key.insert(key, make_manifest_stub_dto(p, &zero_meta, loading));
                        continue;
                    }
                    let mut dto = entry.to_dto();
                    if !state_cl.is_inactive_db_failed_cached(p, stamp) {
                        dto.summary_loading = true;
                        stale_for_bg_refresh.push((p.clone(), stamp));
                    }
                    by_key.insert(key, dto);
                    continue;
                }
                if let Ok(meta) = Database::peek_manifest_meta(p) {
                    if meta.active_segments <= INSTANT_SUMMARY_MAX_SEGMENTS {
                        let stamp_before = db_dir_stamp(p);
                        if !state_cl.is_inactive_db_failed_cached(p, stamp_before) {
                            match Database::read_lightweight_summary(p) {
                                Ok(lw) => {
                                    let fresh_stamp = db_dir_stamp(p);
                                    let dto = summarize_lightweight_db(lw, p, false);
                                    if fresh_stamp == stamp_before {
                                        state_cl.cache_inactive_db_summary(
                                            p.clone(),
                                            fresh_stamp,
                                            dto.clone(),
                                        );
                                        persisted_upserts.push((
                                            key.clone(),
                                            PersistedDbSummaryEntry::from_dto(fresh_stamp, &dto),
                                        ));
                                    }
                                    by_key.insert(key, dto);
                                }
                                Err(_) => {
                                    state_cl.record_inactive_db_failed(p, stamp_before);
                                    by_key.insert(key, make_manifest_stub_dto(p, &meta, false));
                                }
                            }
                        } else {
                            by_key.insert(key, make_manifest_stub_dto(p, &meta, false));
                        }
                    } else if state_cl.is_inactive_db_failed_cached(p, stamp) {
                        by_key.insert(key, make_manifest_stub_dto(p, &meta, false));
                    } else {
                        by_key.insert(key, make_manifest_stub_dto(p, &meta, true));
                        stale_for_bg_refresh.push((p.clone(), stamp));
                    }
                }
            }

            // Atomically patch only changed/removed keys in `config.sqlite::db_summaries_cache`
            // so concurrent `h2n5-db-meta` updates are never clobbered.
            let persisted_removals: Vec<String> = persisted_cache
                .keys()
                .filter(|k| !by_key.contains_key(*k))
                .cloned()
                .collect();
            patch_persisted_db_summaries(&state_cl, &persisted_upserts, &persisted_removals);

            // 3. Deterministic order: active DB first, then saved recent order, then any remaining open DBs
            let mut out = Vec::with_capacity(by_key.len());
            if let Some(ref ap) = active_opt {
                if let Some(dto) = by_key.remove(&db_path_key(ap)) {
                    out.push(dto);
                }
            }
            for p in &saved_recents {
                if let Some(dto) = by_key.remove(&db_path_key(p)) {
                    out.push(dto);
                }
            }
            let mut rest: Vec<DatabaseInfoDto> = by_key.into_values().collect();
            rest.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
            out.extend(rest);
            Ok((out, stale_for_bg_refresh))
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let has_stale = !stale_for_bg_refresh.is_empty();
    if has_stale {
        spawn_inactive_db_summary_refresh(state.clone(), stale_for_bg_refresh);
    }

    Ok(Json(ListDatabasesResponse {
        active_path: active_str,
        databases,
        summaries_refreshing: has_stale || state.is_inactive_db_refresh_active(),
    }))
}

#[derive(Deserialize)]
pub struct OpenOrCreateDbRequest {
    pub path: String,
    #[serde(default = "default_true")]
    pub create_if_missing: bool,
    #[serde(default = "default_true")]
    pub activate: bool,
}

fn default_true() -> bool {
    true
}

pub async fn open_or_create_database(
    State(state): State<Arc<AppState>>,
    Json(req): Json<OpenOrCreateDbRequest>,
) -> ApiResult<Json<DatabaseInfoDto>> {
    let trimmed = req.path.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("database path cannot be empty"));
    }
    let path = PathBuf::from(trimmed);
    let state_cl = state.clone();
    let create_if_missing = req.create_if_missing;
    let activate = req.activate;

    let info = tokio::task::spawn_blocking(move || -> ApiResult<DatabaseInfoDto> {
        let (norm, db_arc) = state_cl.open_or_create_db(&path, create_if_missing, activate)?;
        let is_active = state_cl
            .active_db()
            .ok()
            .is_some_and(|(ap, _)| ap == norm);
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let dto = summarize_db(&db, &norm, is_active)?;
        let key = db_path_key(&norm);
        let stamp = db_dir_stamp(&norm);
        patch_persisted_db_summaries(
            &state_cl,
            &[(key, PersistedDbSummaryEntry::from_dto(stamp, &dto))],
            &[],
        );
        Ok(dto)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(info))
}

#[derive(Deserialize)]
pub struct SetActiveDbRequest {
    pub path: String,
}

pub async fn set_active_database(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SetActiveDbRequest>,
) -> ApiResult<Json<DatabaseInfoDto>> {
    let trimmed = req.path.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("database path cannot be empty"));
    }
    let path = PathBuf::from(trimmed);
    let state_cl = state.clone();

    let info = tokio::task::spawn_blocking(move || -> ApiResult<DatabaseInfoDto> {
        let (norm, db_arc) = state_cl.set_active_db(&path)?;
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let dto = summarize_db(&db, &norm, true)?;
        let key = db_path_key(&norm);
        let stamp = db_dir_stamp(&norm);
        patch_persisted_db_summaries(
            &state_cl,
            &[(key, PersistedDbSummaryEntry::from_dto(stamp, &dto))],
            &[],
        );
        Ok(dto)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(info))
}

#[derive(Deserialize)]
pub struct DeleteDbRequest {
    pub path: String,
}

pub async fn delete_database(
    State(state): State<Arc<AppState>>,
    Json(req): Json<DeleteDbRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let trimmed = req.path.trim().to_string();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("database path cannot be empty"));
    }
    let state_cl = state.clone();
    let path_for_del = PathBuf::from(&trimmed);
    let freed_bytes = tokio::task::spawn_blocking(move || state_cl.delete_database(&path_for_del))
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(serde_json::json!({
        "ok": true,
        "deleted": trimmed,
        "freed_bytes": freed_bytes,
    })))
}

#[derive(Serialize)]
pub struct BackfillTournamentsResponse {
    pub ok: bool,
    pub segments_scanned: usize,
    pub segments_written: usize,
    pub hands_tagged: u64,
}

/// Backfills `tournament_hashes.bin` sidecar files on existing segments of the active DB
/// (non-destructive, reads raw headers only) so MTT re-entry & late-reg metrics work immediately.
pub async fn backfill_tournaments(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<BackfillTournamentsResponse>> {
    let (db_path, db_arc) = state.active_db()?;
    let _import_guard = state.try_acquire_import_lock(&db_path)?;
    let state_cl = state.clone();
    let db_path_cl = db_path.clone();

    let report = tokio::task::spawn_blocking(
        move || -> ApiResult<pd_storage::TournamentBackfillReport> {
            let mut db = db_arc
                .write()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            let rep = db.backfill_tournament_hashes()?;
            state_cl.update_cached_db_meta(
                &db_path_cl,
                db.fast_live_hand_count(),
                Some(db.db_snapshot_sig()),
            );
            Ok(rep)
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let db_str = db_path.display().to_string();
    state.invalidate_db_caches(&db_str);
    if let Ok(mut ic) = state.inactive_db_cache.lock() {
        ic.remove(&db_path);
    }

    Ok(Json(BackfillTournamentsResponse {
        ok: true,
        segments_scanned: report.segments_scanned,
        segments_written: report.segments_written,
        hands_tagged: report.hands_tagged,
    }))
}

#[derive(Serialize)]
pub struct BackfillFormatsBuyinsResponse {
    pub ok: bool,
    pub segments_scanned: usize,
    pub segments_written: usize,
    pub hands_updated: u64,
    pub tourney_segments_written: usize,
    pub tourney_hands_tagged: u64,
}

/// Reclassifies existing `.pddb` tournament formats and buy-ins/currencies in place from
/// compressed raw headers (and runs tournament hash backfill) without full re-import.
pub async fn backfill_formats_buyins(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<BackfillFormatsBuyinsResponse>> {
    let (db_path, db_arc) = state.active_db()?;
    let _import_guard = state.try_acquire_import_lock(&db_path)?;
    let state_cl = state.clone();
    let db_path_cl = db_path.clone();

    let (h_rep, t_rep) = tokio::task::spawn_blocking(
        move || -> ApiResult<(pd_storage::HeaderBackfillReport, pd_storage::TournamentBackfillReport)> {
            // Ensure missing `tournament_hashes.bin` exist BEFORE sibling `Mtt -> MysteryBounty` promotion.
            let need_th = {
                let db = db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                db.needs_tournament_hashes_backfill()
            };
            let t_rep = if need_th {
                let mut db = db_arc
                    .write()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                db.backfill_tournament_hashes()?
            } else {
                pd_storage::TournamentBackfillReport::default()
            };
            // Phase 1: decompress & scan `raw_blocks.zst` under shared read lock so read endpoints stay responsive.
            let prepared = {
                let db = db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                db.scan_header_backfill_deltas(
                    pd_parsers::tournament_meta::reclassify_raw_header_with_source,
                )?
            };
            // Phase 2: brief write lock to swap modified segment headers & apply tournament summaries.
            let mut db = db_arc
                .write()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            let h_rep = db.commit_header_backfill(prepared)?;
            let stored_sums = db.list_tournament_summaries()?;
            if !stored_sums.is_empty() {
                let _ = db.apply_tournament_summaries_to_segments(&stored_sums)?;
            }
            let _ = db.checkpoint_meta_passive();
            state_cl.update_cached_db_meta(
                &db_path_cl,
                db.fast_live_hand_count(),
                Some(db.db_snapshot_sig()),
            );
            Ok((h_rep, t_rep))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let db_str = db_path.display().to_string();
    state.invalidate_db_caches(&db_str);
    if let Ok(mut ic) = state.inactive_db_cache.lock() {
        ic.remove(&db_path);
    }

    Ok(Json(BackfillFormatsBuyinsResponse {
        ok: true,
        segments_scanned: h_rep.segments_scanned,
        segments_written: h_rep.segments_written,
        hands_updated: h_rep.hands_updated,
        tourney_segments_written: t_rep.segments_written,
        tourney_hands_tagged: t_rep.hands_tagged,
    }))
}

#[derive(Serialize)]
pub struct RebuildSummaryResponse {
    pub ok: bool,
    pub players_updated: u64,
}

/// Rebuilds `meta.sqlite::player_summary` for the active database on explicit user action
/// (e.g., to clear `summary_dirty` after an interrupted import on a >1M-hand DB).
pub async fn rebuild_database_summary(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<RebuildSummaryResponse>> {
    let (db_path, db_arc) = state.active_db()?;
    let _import_guard = state.try_acquire_import_lock(&db_path)?;
    let state_cl = state.clone();
    let db_path_cl = db_path.clone();

    let players_updated = tokio::task::spawn_blocking(move || -> ApiResult<u64> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let before_sig = db.db_snapshot_sig();
        let res = db.rebuild_player_summary_cancellable(None);
        if res.is_ok() || db.db_snapshot_sig() != before_sig {
            let _ = db.checkpoint_meta_passive();
            state_cl.update_cached_db_meta(
                &db_path_cl,
                db.fast_live_hand_count(),
                Some(db.db_snapshot_sig()),
            );
            let db_str = strip_windows_unc_prefix_str(&db_path_cl.display().to_string());
            state_cl.invalidate_db_caches(&db_str);
            if let Ok(mut ic) = state_cl.inactive_db_cache.lock() {
                ic.remove(&db_path_cl);
            }
        }
        Ok(res?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(RebuildSummaryResponse {
        ok: true,
        players_updated,
    }))
}
// ============================================================================

#[derive(Clone, Debug, Serialize)]
pub struct GlobalSettingsDto {
    pub h2n_config_dir: String,
    pub h2n_config_connected: bool,
    pub antifraud_profiles_dir: Option<String>,
    pub last_db_path: Option<String>,
    pub recent_dbs: Vec<String>,
    pub sizing_buckets: crate::state::SizingBucketsConfig,
    pub ui_language: String,
    pub ui_theme: String,
    /// Server-side persisted map of `{ db_path -> ActiveSubjectInfo }` in `config.sqlite`,
    /// guaranteeing active Alias / Player selection survives app restarts even if localhost port changes.
    pub last_subject_by_db: serde_json::Value,
    /// Server-side persisted UI preferences map (zoom, date ranges, table columns/widths, replayer mode, etc.)
    /// stored in `config.sqlite` so settings never reset across restarts or port changes.
    pub ui_prefs: serde_json::Value,
    /// Optional anonymous `"Hero"` -> real nick renaming during import (GG / CoinPoker originals).
    pub import_rename_hero_enabled: bool,
    pub import_rename_hero_nick: String,
    pub hero_nick_presets: Vec<String>,
}

#[derive(Deserialize)]
pub struct SetLastSubjectEntry {
    pub db_path: String,
    pub subject: serde_json::Value,
}

#[derive(Deserialize, Default)]
pub struct UpdateSettingsRequest {
    #[serde(default)]
    pub h2n_config_dir: Option<String>,
    #[serde(default)]
    pub antifraud_profiles_dir: Option<String>,
    #[serde(default)]
    pub sizing_buckets: Option<crate::state::SizingBucketsConfig>,
    #[serde(default)]
    pub ui_language: Option<String>,
    #[serde(default)]
    pub ui_theme: Option<String>,
    #[serde(default)]
    pub last_subject_by_db: Option<serde_json::Value>,
    #[serde(default)]
    pub set_last_subject: Option<SetLastSubjectEntry>,
    /// Shallow key-level patch merged into `ui_prefs_json` (`null` removes a key).
    #[serde(default)]
    pub patch_ui_prefs: Option<serde_json::Value>,
    #[serde(default)]
    pub import_rename_hero_enabled: Option<bool>,
    #[serde(default)]
    pub import_rename_hero_nick: Option<String>,
    #[serde(default)]
    pub hero_nick_presets: Option<Vec<String>>,
}

fn normalize_subject_db_key(raw: &str) -> String {
    let cleaned = strip_windows_unc_prefix_str(raw.trim()).replace('\\', "/");
    let trimmed = cleaned.trim_end_matches('/');
    #[cfg(windows)]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}

fn read_settings_dto(state: &AppState) -> ApiResult<GlobalSettingsDto> {
    let h2n_opt = state.effective_h2n_config_dir_opt();
    let h2n_config_dir = h2n_opt
        .as_ref()
        .map(|p| strip_windows_unc_prefix_str(&p.display().to_string()))
        .unwrap_or_default();
    let h2n_config_connected = !h2n_config_dir.is_empty();
    let sizing_buckets = state.sizing_buckets();
    let ui_language = state.ui_language();
    let ui_theme = state.ui_theme();

    let cfg = state
        .global_config
        .lock()
        .map_err(|_| ApiError::internal("global config lock poisoned"))?;
    let antifraud_profiles_dir = cfg
        .get_setting(SETTING_ANTIFRAUD_PROFILES_DIR)?
        .filter(|s| !s.trim().is_empty());
    let last_db_path = cfg.get_last_db_path()?;
    let recent_dbs = cfg.get_recent_dbs()?;
    let last_subject_by_db = cfg
        .get_setting(pd_storage::SETTING_LAST_SUBJECT_BY_DB)?
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    let ui_prefs = cfg
        .get_setting(pd_storage::SETTING_UI_PREFS)?
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    let import_rename_hero_enabled = cfg
        .get_setting(pd_storage::SETTING_IMPORT_RENAME_HERO_ENABLED)?
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let import_rename_hero_nick = cfg
        .get_setting(pd_storage::SETTING_IMPORT_RENAME_HERO_NICK)?
        .unwrap_or_default();
    let hero_nick_presets: Vec<String> = cfg
        .get_setting(pd_storage::SETTING_HERO_NICK_PRESETS)?
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default();
    Ok(GlobalSettingsDto {
        h2n_config_dir,
        h2n_config_connected,
        antifraud_profiles_dir,
        last_db_path,
        recent_dbs,
        sizing_buckets,
        ui_language,
        ui_theme,
        last_subject_by_db,
        ui_prefs,
        import_rename_hero_enabled,
        import_rename_hero_nick,
        hero_nick_presets,
    })
}

pub async fn get_settings(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<GlobalSettingsDto>> {
    let dto = tokio::task::spawn_blocking(move || read_settings_dto(&state))
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(dto))
}

pub async fn update_settings(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpdateSettingsRequest>,
) -> ApiResult<Json<GlobalSettingsDto>> {
    let dto = tokio::task::spawn_blocking(move || -> ApiResult<GlobalSettingsDto> {
        {
            let mut cfg = state
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            if let Some(ref h2n_dir) = req.h2n_config_dir {
                let trimmed = h2n_dir.trim();
                // Explicitly store empty string when user clicks "Отключить" so auto-detect never re-connects!
                cfg.set_setting(pd_storage::SETTING_H2N_CONFIG_DIR, trimmed)?;
                if let Ok(mut cache) = state.h2n_cache.lock() {
                    cache.clear();
                }
            }
            if let Some(ref af_dir) = req.antifraud_profiles_dir {
                let trimmed = af_dir.trim();
                if trimmed.is_empty() {
                    let _ = cfg.delete_setting(SETTING_ANTIFRAUD_PROFILES_DIR)?;
                } else {
                    cfg.set_setting(SETTING_ANTIFRAUD_PROFILES_DIR, trimmed)?;
                }
            }
            if let Some(ref buckets) = req.sizing_buckets {
                let clean = buckets.sanitized();
                let raw = serde_json::to_string(&clean)?;
                cfg.set_setting(pd_storage::SETTING_SIZING_BUCKETS, &raw)?;
            }
            if let Some(ref lang) = req.ui_language {
                let norm = lang.trim().to_ascii_lowercase();
                if norm == "ru" || norm == "en" {
                    cfg.set_setting(pd_storage::SETTING_UI_LANGUAGE, &norm)?;
                }
            }
            if let Some(ref theme) = req.ui_theme {
                let norm = theme.trim().to_ascii_lowercase();
                if matches!(norm.as_str(), "dark" | "light" | "neon" | "aqua") {
                    cfg.set_setting(pd_storage::SETTING_UI_THEME, &norm)?;
                }
            }
            if req.last_subject_by_db.is_some() || req.set_last_subject.is_some() {
                let mut map: serde_json::Map<String, serde_json::Value> = cfg
                    .get_setting(pd_storage::SETTING_LAST_SUBJECT_BY_DB)?
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                if let Some(serde_json::Value::Object(incoming)) = req.last_subject_by_db {
                    for (k, v) in incoming {
                        let nk = normalize_subject_db_key(&k);
                        if !nk.is_empty() && v.is_object() {
                            map.insert(nk, v);
                        }
                    }
                }
                if let Some(entry) = req.set_last_subject {
                    let nk = normalize_subject_db_key(&entry.db_path);
                    if !nk.is_empty() {
                        if entry.subject.is_null() {
                            map.remove(&nk);
                        } else if entry.subject.is_object() {
                            map.insert(nk, entry.subject);
                        }
                    }
                }
                while map.len() > 64 {
                    if let Some(first_key) = map.keys().next().cloned() {
                        map.remove(&first_key);
                    } else {
                        break;
                    }
                }
                let raw = serde_json::to_string(&serde_json::Value::Object(map))?;
                cfg.set_setting(pd_storage::SETTING_LAST_SUBJECT_BY_DB, &raw)?;
            }
            if let Some(serde_json::Value::Object(patch)) = req.patch_ui_prefs {
                let mut map: serde_json::Map<String, serde_json::Value> = cfg
                    .get_setting(pd_storage::SETTING_UI_PREFS)?
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                for (k, v) in patch {
                    let key = k.trim();
                    if key.is_empty() || key.len() > 96 {
                        continue;
                    }
                    if v.is_null() {
                        map.remove(key);
                    } else {
                        map.insert(key.to_string(), v);
                    }
                }
                while map.len() > 128 {
                    if let Some(first_key) = map.keys().next().cloned() {
                        map.remove(&first_key);
                    } else {
                        break;
                    }
                }
                let raw = serde_json::to_string(&serde_json::Value::Object(map))?;
                if raw.len() <= 256 * 1024 {
                    cfg.set_setting(pd_storage::SETTING_UI_PREFS, &raw)?;
                }
            }
            if let Some(enabled) = req.import_rename_hero_enabled {
                cfg.set_setting(
                    pd_storage::SETTING_IMPORT_RENAME_HERO_ENABLED,
                    if enabled { "1" } else { "0" },
                )?;
            }
            if let Some(ref nick) = req.import_rename_hero_nick {
                let clean = sanitize_hero_rename_nick(nick);
                cfg.set_setting(pd_storage::SETTING_IMPORT_RENAME_HERO_NICK, &clean)?;
                if !clean.is_empty() && req.hero_nick_presets.is_none() {
                    let _ = push_hero_nick_preset(&mut cfg, &clean);
                }
            }
            if let Some(ref presets) = req.hero_nick_presets {
                let mut clean_list: Vec<String> = Vec::new();
                for p in presets {
                    let c = sanitize_hero_rename_nick(p);
                    if !c.is_empty() && !clean_list.iter().any(|x| x.eq_ignore_ascii_case(&c)) {
                        clean_list.push(c);
                    }
                    if clean_list.len() >= 16 {
                        break;
                    }
                }
                let raw = serde_json::to_string(&clean_list)?;
                cfg.set_setting(pd_storage::SETTING_HERO_NICK_PRESETS, &raw)?;
            }
        }
        read_settings_dto(&state)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(dto))
}

// ============================================================================
// Streaming Chunked Importer (`POST /api/import`, `POST /api/import/start`,
// `GET /api/import/jobs`, `GET /api/import/jobs/{job_id}`,
// `POST /api/import/jobs/{job_id}/cancel`)
// ============================================================================

pub(crate) fn sanitize_hero_rename_nick(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("hero") {
        return String::new();
    }
    trimmed
        .chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\t')
        .take(64)
        .collect::<String>()
        .trim()
        .to_string()
}

pub(crate) fn push_hero_nick_preset(cfg: &mut pd_storage::GlobalConfigStore, nick: &str) -> ApiResult<()> {
    let clean = sanitize_hero_rename_nick(nick);
    if clean.is_empty() {
        return Ok(());
    }
    let mut presets: Vec<String> = cfg
        .get_setting(pd_storage::SETTING_HERO_NICK_PRESETS)?
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default();
    presets.retain(|x| !x.eq_ignore_ascii_case(&clean));
    presets.insert(0, clean);
    presets.truncate(16);
    let raw = serde_json::to_string(&presets)?;
    cfg.set_setting(pd_storage::SETTING_HERO_NICK_PRESETS, &raw)?;
    Ok(())
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len()
        && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn has_hero_seat_suffix(rest: &str) -> bool {
    if rest.is_empty() {
        return true;
    }
    const SEAT_SUFFIXES: &[&str] = &[
        " (",
        "(",
        ":",
        " folded",
        " showed",
        " mucked",
        " collected",
        " won",
        " lost",
        " didn't",
        " doesn't",
        " is sitting",
        " has ",
        "]",
    ];
    SEAT_SUFFIXES
        .iter()
        .any(|sfx| starts_with_ignore_ascii_case(rest, sfx))
}

fn has_hero_action_suffix(rest: &str) -> bool {
    const ACTION_SUFFIXES: &[&str] = &[
        " (",
        ":",
        " posts",
        " folds",
        " folded",
        " calls",
        " checks",
        " bets",
        " raises",
        " shows",
        " showed",
        " mucks",
        " mucked",
        " collected",
        " won",
        " doesn't",
        " didn't",
        " is sitting",
        " has ",
        "]",
    ];
    ACTION_SUFFIXES
        .iter()
        .any(|sfx| starts_with_ignore_ascii_case(rest, sfx))
}

fn raw_has_dealt_to_hero(raw: &str) -> bool {
    raw.lines().any(|line| {
        let core = line.trim_start().trim_end_matches('\r');
        if let Some(rest) = core.strip_prefix("Dealt to ") {
            if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(b"hero") {
                let after = &rest[4..];
                return after.is_empty()
                    || after.starts_with(" [")
                    || after.starts_with('[')
                    || after.starts_with(" (");
            }
        }
        false
    })
}

/// Token-safe replacement of anonymous `"Hero"` player occurrences inside a raw hand history text
/// (leaves table names like `Table 'Heroic9'` and composite nicks like `"Hero 123"` untouched).
pub(crate) fn replace_hero_in_raw_text(raw: &str, target_nick: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 64);
    let mut first = true;
    for line in raw.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        let (core, cr) = match line.strip_suffix('\r') {
            Some(stripped) => (stripped, "\r"),
            None => (line, ""),
        };
        if let Some(rest) = core.strip_prefix("Seat ") {
            if let Some(colon_pos) = rest.find(": ") {
                let seat_part = &rest[..colon_pos];
                if !seat_part.is_empty() && seat_part.bytes().all(|b| b.is_ascii_digit()) {
                    let after_colon = &rest[colon_pos + 2..];
                    if after_colon
                        .as_bytes()
                        .get(..4)
                        .is_some_and(|b| b.eq_ignore_ascii_case(b"hero"))
                        && has_hero_seat_suffix(&after_colon[4..])
                    {
                        out.push_str("Seat ");
                        out.push_str(seat_part);
                        out.push_str(": ");
                        out.push_str(target_nick);
                        out.push_str(&after_colon[4..]);
                        out.push_str(cr);
                        continue;
                    }
                }
            }
        }
        if let Some(rest) = core.strip_prefix("Dealt to ") {
            if rest
                .as_bytes()
                .get(..4)
                .is_some_and(|b| b.eq_ignore_ascii_case(b"hero"))
            {
                let after = &rest[4..];
                if after.is_empty()
                    || after.starts_with(" [")
                    || after.starts_with('[')
                    || after.starts_with(" (")
                {
                    out.push_str("Dealt to ");
                    out.push_str(target_nick);
                    out.push_str(after);
                    out.push_str(cr);
                    continue;
                }
            }
        }
        if let Some(idx) = core.find(") returned to ") {
            let prefix_len = idx + ") returned to ".len();
            let who = core[prefix_len..].trim_end();
            if who.eq_ignore_ascii_case("hero") {
                out.push_str(&core[..prefix_len]);
                out.push_str(target_nick);
                out.push_str(cr);
                continue;
            }
        }
        if core
            .as_bytes()
            .get(..4)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"hero"))
            && has_hero_action_suffix(&core[4..])
        {
            out.push_str(target_nick);
            out.push_str(&core[4..]);
            out.push_str(cr);
            continue;
        }
        out.push_str(core);
        out.push_str(cr);
    }
    out
}

/// Remaps anonymous `"Hero"` seat(s) in imported canonical hands to `target_nick` (and keeps
/// `raw_text` consistent). Leaves already-named hands (e.g. PokerStars `HeroAlpha`) and non-hero
/// villains literally named `"Hero"` untouched, and skips renaming if `target_nick` is already seated.
pub(crate) fn apply_hero_rename_to_chunk(
    hands: &mut [pd_model::CanonicalHand],
    rename_hero_to: Option<&str>,
) {
    let Some(raw_target) = rename_hero_to else {
        return;
    };
    let target = sanitize_hero_rename_nick(raw_target);
    if target.is_empty() {
        return;
    }
    for ch in hands.iter_mut() {
        let dealt_to_hero = raw_has_dealt_to_hero(&ch.raw_text);
        let has_hero = ch.players.iter().any(|p| {
            p.player_name.eq_ignore_ascii_case("hero")
                && (((p.rec.preflop_flags & pd_model::pf_flags::IS_HERO) != 0) || dealt_to_hero)
        });
        if !has_hero {
            continue;
        }
        let target_already_seated = ch
            .players
            .iter()
            .any(|p| p.player_name.eq_ignore_ascii_case(&target));
        if target_already_seated {
            continue;
        }
        for p in &mut ch.players {
            if p.player_name.eq_ignore_ascii_case("hero")
                && (((p.rec.preflop_flags & pd_model::pf_flags::IS_HERO) != 0) || dealt_to_hero)
            {
                p.player_name = target.clone();
            }
        }
        if !ch.raw_text.is_empty() {
            ch.raw_text = replace_hero_in_raw_text(&ch.raw_text, &target);
        }
    }
}

#[derive(Deserialize)]
pub struct ImportRequest {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub paths: Vec<String>,
    /// When `false`, skips storing duplicate raw `.txt` inside `.pddb` (saves ~176-200 B/hand).
    #[serde(default = "default_true")]
    pub store_raw_text: bool,
    #[serde(default)]
    pub threads: Option<usize>,
    /// Optional nick to replace anonymous `"Hero"` seats during import (GG / CoinPoker originals).
    #[serde(default)]
    pub rename_hero_to: Option<String>,
}

fn resolve_import_paths(req: &ImportRequest) -> ApiResult<(Vec<PathBuf>, String)> {
    let mut raw: Vec<String> = Vec::new();
    for p in &req.paths {
        let t = p.trim();
        if !t.is_empty() {
            raw.push(t.to_string());
        }
    }
    if raw.is_empty() {
        let t = req.path.trim();
        if !t.is_empty() {
            raw.push(t.to_string());
        }
    }
    if raw.is_empty() {
        return Err(ApiError::bad_request("import path cannot be empty"));
    }
    let mut out = Vec::with_capacity(raw.len());
    for s in &raw {
        let pb = PathBuf::from(s);
        if !pb.exists() {
            return Err(ApiError::not_found(format!(
                "import source path not found: {}",
                pb.display()
            )));
        }
        out.push(pb);
    }
    let label = if raw.len() == 1 {
        strip_windows_unc_prefix_str(&raw[0])
    } else {
        let first_parent = out[0]
            .parent()
            .map(|p| strip_windows_unc_prefix_str(&p.display().to_string()))
            .unwrap_or_default();
        format!("{} ({} файлов)", first_parent, raw.len())
    };
    Ok((out, label))
}

#[derive(Serialize)]
pub struct ImportResponse {
    pub upload_id: u32,
    pub segment_id: Option<u32>,
    pub source_path: String,
    pub hands_parsed: u64,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    pub cards_merged: u64,
    pub hands_quarantined: u64,
    pub first_hand_uid: Option<u64>,
    pub last_hand_uid: Option<u64>,
    pub rooms: Vec<String>,
    pub duration_ms: f64,
    pub hands_per_sec: f64,
    pub db_size_bytes: u64,
    #[serde(default)]
    pub summaries_imported: usize,
    #[serde(default)]
    pub files_scanned: u64,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub no_hands_recognised: Option<String>,
}

/// Synchronous streaming import using the exact same 50,000-hand chunked streaming engine
/// (All-in EV is ALWAYS ON!).
pub async fn import_hands(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ImportRequest>,
) -> ApiResult<Json<ImportResponse>> {
    let (src_paths, source_str) = resolve_import_paths(&req)?;

    let (db_path, db_arc) = state.active_db()?;
    let import_guard = state.try_acquire_import_lock(&db_path)?;
    let store_raw_text = req.store_raw_text;
    let threads = clamp_import_threads(req.threads);
    let rename_hero_to = req
        .rename_hero_to
        .as_deref()
        .map(sanitize_hero_rename_nick)
        .filter(|s| !s.is_empty());
    let state_bg = state.clone();
    let rename_bg = rename_hero_to.clone();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<ImportResponse> {
        let _guard = import_guard;
        if let Some(ref nick) = rename_bg {
            if let Ok(mut cfg) = state_bg.global_config.lock() {
                let _ = push_hero_nick_preset(&mut cfg, nick);
            }
        }
        let t0 = Instant::now();
        let (upload_id, dedup_handle, known_summaries) = {
            let mut db = db_arc
                .write()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            if state_bg.is_shutting_down() {
                return Err(ApiError::conflict("Импорт прерван при завершении приложения"));
            }
            let id = db.begin_streaming_upload(&source_str, IngestOptions { store_raw_text })?;
            let prefilter = match db.prepare_dedup_prefilter() {
                Ok(pf) => pf,
                Err(e) => {
                    let _ = db.cancel_streaming_upload(id, false);
                    return Err(e.into());
                }
            };
            let known = Arc::new(db.get_tournament_summaries_map().unwrap_or_default());
            (id, Arc::new(prefilter), known)
        };

        struct SyncImportObs {
            files_scanned: AtomicU64,
            warnings: std::sync::Mutex<Vec<String>>,
            no_hands_recognised: std::sync::Mutex<Option<String>>,
        }
        impl SyncImportObs {
            fn new() -> Self {
                Self {
                    files_scanned: AtomicU64::new(0),
                    warnings: std::sync::Mutex::new(Vec::new()),
                    no_hands_recognised: std::sync::Mutex::new(None),
                }
            }
            fn push_warning(&self, msg: String) {
                if let Ok(mut w) = self.warnings.lock() {
                    if w.len() < 50 && !w.iter().any(|existing| existing == &msg) {
                        w.push(msg);
                    }
                }
            }
        }
        impl ImportLiveObserver for SyncImportObs {
            fn on_phase(&self, _: &str, _: Option<&str>) {}
            fn on_discovered(&self, files_total: u64, _: u64) {
                self.files_scanned.fetch_max(files_total, Ordering::Relaxed);
            }
            fn on_file_started(&self, _: &str) {}
            fn on_file_finished(&self, files_done: u64) {
                self.files_scanned.fetch_max(files_done, Ordering::Relaxed);
            }
            fn on_warning(&self, msg: String) {
                self.push_warning(msg);
            }
            fn on_no_hands_recognised(&self, msg: &str) {
                if let Ok(mut g) = self.no_hands_recognised.lock() {
                    if g.is_none() {
                        *g = Some(msg.to_string());
                    }
                }
            }
            fn on_archive_entry_failed(&self, msg: &str) {
                self.push_warning(msg.to_string());
            }
            fn on_entry_error(&self, source: &str, msg: &str) {
                if source.is_empty() {
                    self.push_warning(msg.to_string());
                } else {
                    self.push_warning(format!("{source}: {msg}"));
                }
            }
        }

        let sync_obs = SyncImportObs::new();
        let obs = crate::importer::SummaryCollector::new(&sync_obs);
        let job_cancel = Arc::new(AtomicBool::new(false));
        let state_prog = Arc::clone(&state_bg);
        let cancel_prog = Arc::clone(&job_cancel);
        let cancel_chunk = Arc::clone(&job_cancel);
        let bytes_counter = Arc::new(AtomicU64::new(0));
        let tmp_guard = DbImportTmpGuard::for_db(&db_path);
        let rename_gg_hero = rename_hero_to
            .as_deref()
            .is_some_and(|n| !n.is_empty() && !n.eq_ignore_ascii_case("hero"));
        let stream_res = stream_process_paths_with_dedup_and_rename_in_dir(
            &src_paths,
            store_raw_text,
            threads,
            Some(tmp_guard.path()),
            Arc::clone(&job_cancel),
            bytes_counter,
            None,
            None,
            Some(dedup_handle),
            &obs,
            rename_gg_hero,
            move |_| {
                if state_prog.is_shutting_down() {
                    cancel_prog.store(true, Ordering::Release);
                }
            },
            |mut canonical_hands, quarantined, _prog| {
                if state_bg.is_shutting_down() {
                    cancel_chunk.store(true, Ordering::Release);
                    return Err(anyhow::anyhow!("import cancelled during shutdown"));
                }
                apply_hero_rename_to_chunk(&mut canonical_hands, rename_hero_to.as_deref());
                if !known_summaries.is_empty() {
                    crate::importer::enrich_chunk_from_summaries(
                        &mut canonical_hands,
                        &known_summaries,
                    );
                }
                let prepared = {
                    let mut db = db_arc
                        .write()
                        .map_err(|_| anyhow::anyhow!("db lock poisoned"))?;
                    if state_bg.is_shutting_down() {
                        cancel_chunk.store(true, Ordering::Release);
                        return Err(anyhow::anyhow!("import cancelled during shutdown"));
                    }
                    db.prepare_upload_chunk(upload_id, canonical_hands, quarantined)?
                };
                // Heavy parallel sort + Zstd compression + disk write runs OFF the DB write lock!
                let built = prepared.build_segment()?;
                if state_bg.is_shutting_down() {
                    built.discard();
                    cancel_chunk.store(true, Ordering::Release);
                    return Err(anyhow::anyhow!("import cancelled during shutdown"));
                }
                let (h_cnt, sig) = {
                    let mut db = db_arc
                        .write()
                        .map_err(|_| anyhow::anyhow!("db lock poisoned"))?;
                    if state_bg.is_shutting_down() {
                        built.discard();
                        cancel_chunk.store(true, Ordering::Release);
                        return Err(anyhow::anyhow!("import cancelled during shutdown"));
                    }
                    db.commit_prepared_chunk(built)?;
                    (db.fast_live_hand_count(), db.db_snapshot_sig())
                };
                state_bg.update_cached_db_meta(&db_path, h_cnt, Some(sig));
                Ok(())
            },
        );

        let collected_sums = obs.take_summaries();
        let (receipt, summaries_imported) = match stream_res {
            Ok((cancelled, fast_deduped, fast_rooms)) => {
                let mut db = db_arc
                    .write()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                if cancelled || state_bg.is_shutting_down() {
                    let _ = db.cancel_streaming_upload(upload_id, false);
                    state_bg.update_cached_db_meta(
                        &db_path,
                        db.fast_live_hand_count(),
                        Some(db.db_snapshot_sig()),
                    );
                    return Err(ApiError::conflict("Импорт прерван при завершении приложения"));
                }
                let mut post_err: Option<ApiError> = None;
                if fast_deduped > 0 {
                    if let Err(e) = db.record_fast_deduped(upload_id, fast_deduped, &fast_rooms) {
                        post_err.get_or_insert_with(|| ApiError::from(e));
                    }
                }
                let sums_saved = if post_err.is_none() {
                    match crate::importer::finalize_import_summaries(&mut db, collected_sums) {
                        Ok((n, _)) => n,
                        Err(e) => {
                            post_err.get_or_insert_with(|| ApiError::from(e));
                            0
                        }
                    }
                } else {
                    0
                };
                if let Some(err) = post_err {
                    let _ = db.cancel_streaming_upload(upload_id, false);
                    state_bg.update_cached_db_meta(
                        &db_path,
                        db.fast_live_hand_count(),
                        Some(db.db_snapshot_sig()),
                    );
                    return Err(err);
                }
                let r = db.finish_streaming_upload(upload_id)?;
                state_bg.update_cached_db_meta(
                    &db_path,
                    db.fast_live_hand_count(),
                    Some(db.db_snapshot_sig()),
                );
                (r, sums_saved)
            }
            Err(err) => {
                if let Ok(mut db) = db_arc.write() {
                    let rollback = !state_bg.is_shutting_down();
                    let _ = db.cancel_streaming_upload(upload_id, rollback);
                    state_bg.update_cached_db_meta(
                        &db_path,
                        db.fast_live_hand_count(),
                        Some(db.db_snapshot_sig()),
                    );
                }
                return Err(ApiError::bad_request(err.to_string()));
            }
        };

        let elapsed = t0.elapsed();
        let duration_ms = elapsed.as_secs_f64() * 1000.0;
        let total_processed = receipt.hands_parsed + receipt.hands_quarantined;
        let hands_per_sec = if elapsed.as_secs_f64() > 0.0 {
            total_processed as f64 / elapsed.as_secs_f64()
        } else {
            0.0
        };
        let db_size_bytes = dir_size_bytes(&db_path);

        let files_scanned = sync_obs.files_scanned.load(Ordering::Relaxed);
        let mut warnings = sync_obs
            .warnings
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        warnings.splice(
            0..0,
            crate::importer::hidden_seat_warnings(&receipt.hidden_seats),
        );
        let no_hands_recognised = sync_obs
            .no_hands_recognised
            .lock()
            .ok()
            .and_then(|mut g| g.take());

        Ok(ImportResponse {
            upload_id: receipt.upload_id,
            segment_id: receipt.segment_id,
            source_path: source_str,
            hands_parsed: receipt.hands_parsed,
            hands_inserted: receipt.hands_inserted,
            hands_deduped: receipt.hands_deduped,
            cards_merged: receipt.cards_merged,
            hands_quarantined: receipt.hands_quarantined,
            first_hand_uid: receipt.first_hand_uid,
            last_hand_uid: receipt.last_hand_uid,
            rooms: receipt.rooms,
            duration_ms,
            hands_per_sec,
            db_size_bytes,
            summaries_imported,
            files_scanned,
            warnings,
            no_hands_recognised,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Serialize)]
pub struct StartImportResponse {
    pub job_id: String,
    pub status: String,
    pub path: String,
    pub store_raw_text: bool,
}

/// Starts an asynchronous background streaming import job (`POST /api/import/start`).
/// Streams in 50,000-hand chunks with All-in EV ALWAYS ON, lock-free segment Zstd writes,
/// and worker-side duplicate prefiltering (100k+ hands/s on re-imports).
pub async fn start_import_job(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ImportRequest>,
) -> ApiResult<Json<StartImportResponse>> {
    let (src_paths, clean_source) = resolve_import_paths(&req)?;

    let (db_path, db_arc) = state.active_db()?;
    let import_guard = state.try_acquire_import_lock(&db_path)?;
    let clean_db_path = strip_windows_unc_prefix_str(&db_path.display().to_string());
    let store_raw_text = req.store_raw_text;
    let threads = clamp_import_threads(req.threads);
    let rename_hero_to = req
        .rename_hero_to
        .as_deref()
        .map(sanitize_hero_rename_nick)
        .filter(|s| !s.is_empty());
    let rename_prep = rename_hero_to.clone();
    let state_prep = state.clone();
    let db_prep = db_arc.clone();
    let db_path_prep = db_path.clone();
    let initial_size = tokio::task::spawn_blocking(move || -> u64 {
        if let Some(ref nick) = rename_prep {
            if let Ok(mut cfg) = state_prep.global_config.lock() {
                let _ = push_hero_nick_preset(&mut cfg, nick);
            }
        }
        db_prep
            .read()
            .map(|db| db.fast_disk_bytes())
            .unwrap_or_else(|_| dir_size_bytes(&db_path_prep))
    })
    .await
    .unwrap_or(0);
    let job = state.import_jobs.create_job_for_db(
        clean_db_path,
        clean_source.clone(),
        store_raw_text,
        initial_size,
    );
    if state.is_shutting_down() {
        job.finish("cancelled", initial_size, None);
        return Err(ApiError::conflict(
            "Приложение завершает работу — импорт отменён.",
        ));
    }
    let job_id = job.job_id.clone();
    let resp_path = clean_source.clone();

    let job_bg = job.clone();
    let state_bg = state.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = import_guard;
        job_bg.on_phase("indexing", None);
        let (upload_id, dedup_handle, known_summaries) = match db_arc.write() {
            Ok(mut db) => {
                if job_bg.cancel.load(Ordering::Acquire) || state_bg.is_shutting_down() {
                    drop(db);
                    job_bg.finish("cancelled", initial_size, None);
                    return;
                }
                match db
                    .begin_streaming_upload(&clean_source, IngestOptions { store_raw_text })
                    .and_then(|id| match db.prepare_dedup_prefilter() {
                        Ok(pf) => Ok((
                            id,
                            Arc::new(pf),
                            Arc::new(db.get_tournament_summaries_map().unwrap_or_default()),
                        )),
                        Err(e) => {
                            let _ = db.cancel_streaming_upload(id, false);
                            Err(e)
                        }
                    }) {
                    Ok(pair) => pair,
                    Err(e) => {
                        job_bg.finish("error", dir_size_bytes(&db_path), Some(e.to_string()));
                        return;
                    }
                }
            }
            Err(_) => {
                job_bg.finish("error", dir_size_bytes(&db_path), Some("db lock poisoned".into()));
                return;
            }
        };
        job_bg.set_upload_id(upload_id);

        if job_bg.cancel.load(Ordering::Acquire) || state_bg.is_shutting_down() {
            if let Ok(mut db) = db_arc.write() {
                let _ = db.cancel_streaming_upload(upload_id, false);
            }
            job_bg.finish("cancelled", dir_size_bytes(&db_path), None);
            return;
        }

        let cancel = job_bg.cancel.clone();
        let bytes_counter = job_bg.bytes_read.clone();
        let live_hands_counter = job_bg.live_hands.clone();
        let fast_deduped_counter = job_bg.fast_deduped.clone();
        let job_file = job_bg.clone();
        let job_chunk = job_bg.clone();
        let db_path_chunk = db_path.clone();
        let state_chunk = state_bg.clone();

        // Zero-buffer rendezvous handoff: consumer writes chunk N while producer builds chunk N+1,
        // eliminating the idle 3rd 50k-hand chunk in RAM (~35-45% lower peak import memory!).
        type ParsedChunkMsg = (
            Vec<pd_model::CanonicalHand>,
            Vec<(String, String, pd_model::QuarantineReason)>,
        );
        let (tx, rx) = std::sync::mpsc::sync_channel::<ParsedChunkMsg>(0);
        let cancel_prod = cancel.clone();
        let cancel_cons = cancel.clone();

        let tmp_guard = DbImportTmpGuard::for_db(&db_path);
        let tmp_extract_path = tmp_guard.path().to_path_buf();

        let collector = crate::importer::SummaryCollector::new(job_bg.as_ref());
        let collector_ref = &collector;

        let cancel_tx = Arc::clone(&cancel_prod);
        let cancel_prog = Arc::clone(&cancel_prod);
        let state_prog = Arc::clone(&state_bg);
        let rename_gg_hero = rename_hero_to
            .as_deref()
            .is_some_and(|n| !n.is_empty() && !n.eq_ignore_ascii_case("hero"));
        let stream_res: anyhow::Result<(bool, u64, Vec<String>)> = std::thread::scope(|s| {
            let prod = std::thread::Builder::new()
                .name("pd-import-prod".to_string())
                .stack_size(4 * 1024 * 1024)
                .spawn_scoped(s, move || {
                    let res = stream_process_paths_with_dedup_and_rename_in_dir(
                        &src_paths,
                        store_raw_text,
                        threads,
                        Some(&tmp_extract_path),
                        cancel_prod,
                        bytes_counter,
                        Some(live_hands_counter),
                        Some(fast_deduped_counter),
                        Some(dedup_handle),
                        collector_ref,
                        rename_gg_hero,
                        |prog| {
                            if state_prog.is_shutting_down() {
                                cancel_prog.store(true, Ordering::Release);
                            }
                            job_file.update_file_progress(prog);
                        },
                        |canonical_hands, quarantined, _prog| {
                            if tx.send((canonical_hands, quarantined)).is_err() {
                                if cancel_tx.load(Ordering::Acquire) {
                                    return Ok(());
                                }
                                return Err(anyhow::anyhow!("import writer stopped early"));
                            }
                            Ok(())
                        },
                    );
                    drop(tx);
                    res
                })
                .expect("spawn import producer thread");

            let mut write_err: Option<anyhow::Error> = None;
            let mut approx_db_bytes = initial_size;
            while let Ok((mut canonical_hands, quarantined)) = rx.recv() {
                if cancel_cons.load(Ordering::Acquire) || state_chunk.is_shutting_down() {
                    cancel_cons.store(true, Ordering::Release);
                    break;
                }
                let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<bool> {
                    apply_hero_rename_to_chunk(&mut canonical_hands, rename_hero_to.as_deref());
                    if !known_summaries.is_empty() {
                        crate::importer::enrich_chunk_from_summaries(
                            &mut canonical_hands,
                            &known_summaries,
                        );
                    }
                    let prepared = {
                        let mut db = db_arc
                            .write()
                            .map_err(|_| anyhow::anyhow!("db lock poisoned"))?;
                        if cancel_cons.load(Ordering::Acquire) || state_chunk.is_shutting_down() {
                            return Ok(false);
                        }
                        db.prepare_upload_chunk(upload_id, canonical_hands, quarantined)?
                    };
                    // Heavy sort + Zstd compression + disk I/O runs OFF `db_arc.write()`!
                    let built = prepared.build_segment()?;
                    if cancel_cons.load(Ordering::Acquire) || state_chunk.is_shutting_down() {
                        built.discard();
                        return Ok(false);
                    }
                    let (receipt, h_cnt, sig) = {
                        let mut db = db_arc
                            .write()
                            .map_err(|_| anyhow::anyhow!("db lock poisoned"))?;
                        if cancel_cons.load(Ordering::Acquire) || state_chunk.is_shutting_down() {
                            built.discard();
                            return Ok(false);
                        }
                        let r = db.commit_prepared_chunk(built)?;
                        (r, db.fast_live_hand_count(), db.db_snapshot_sig())
                    };
                    state_chunk.update_cached_db_meta(&db_path_chunk, h_cnt, Some(sig));
                    if let Some(seg_id) = receipt.segment_id {
                        let seg_dir = db_path_chunk
                            .join("segments")
                            .join(pd_storage::segment_dir_name(seg_id));
                        approx_db_bytes = approx_db_bytes.saturating_add(dir_size_bytes(&seg_dir));
                    }
                    let dedup_delta = receipt.hands_inserted.saturating_mul(26);
                    approx_db_bytes = approx_db_bytes.saturating_add(dedup_delta);
                    job_chunk.add_chunk_stats(&ChunkFlushStats {
                        hands_parsed: receipt.hands_parsed,
                        hands_inserted: receipt.hands_inserted,
                        hands_deduped: receipt.hands_deduped,
                        cards_merged: receipt.cards_merged,
                        hands_quarantined: receipt.hands_quarantined,
                        db_size_bytes: approx_db_bytes,
                    });
                    Ok(true)
                }))
                .unwrap_or_else(|payload| {
                    let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                        (*s).to_string()
                    } else if let Some(s) = payload.downcast_ref::<String>() {
                        s.clone()
                    } else {
                        "unknown internal panic".to_string()
                    };
                    Err(anyhow::anyhow!("import writer panic: {msg}"))
                });
                match step {
                    Ok(true) => {}
                    Ok(false) => {
                        cancel_cons.store(true, Ordering::Release);
                        break;
                    }
                    Err(e) => {
                        cancel_cons.store(true, Ordering::Release);
                        write_err = Some(e);
                        break;
                    }
                }
            }
            drop(rx);

            let prod_res = prod
                .join()
                .map_err(|_| anyhow::anyhow!("import producer thread panicked"))?;
            if let Some(e) = write_err {
                return Err(e);
            }
            prod_res
        });

        let collected_sums = collector.take_summaries();
        // The chunks committed so far stay, and so do their merged cards.
        let cancel_upload = |db: &mut pd_storage::Database| {
            if let Ok(receipt) = db.cancel_streaming_upload(upload_id, false) {
                job_bg.report_hidden_seats(&receipt.hidden_seats);
            }
        };
        match stream_res {
            Ok((cancelled, fast_deduped, fast_rooms))
                if !cancelled
                    && !job_bg.cancel.load(Ordering::Acquire)
                    && !state_bg.is_shutting_down() =>
            {
                job_bg.on_phase("finishing", None);
                let mut aborted_by_cancel = false;
                let fin_res = db_arc
                    .write()
                    .map_err(|_| anyhow::anyhow!("db lock poisoned"))
                    .and_then(|mut db| {
                        let mut post_err: Option<anyhow::Error> = None;
                        if fast_deduped > 0 {
                            if let Err(e) =
                                db.record_fast_deduped(upload_id, fast_deduped, &fast_rooms)
                            {
                                post_err.get_or_insert_with(|| anyhow::anyhow!(e));
                            }
                        }
                        if job_bg.cancel.load(Ordering::Acquire) || state_bg.is_shutting_down() {
                            cancel_upload(&mut db);
                            state_bg.update_cached_db_meta(
                                &db_path,
                                db.fast_live_hand_count(),
                                Some(db.db_snapshot_sig()),
                            );
                            aborted_by_cancel = true;
                            return Ok(pd_storage::UploadReceipt {
                                upload_id,
                                segment_id: None,
                                hands_parsed: 0,
                                hands_inserted: 0,
                                hands_deduped: 0,
                                cards_merged: 0,
                                hands_quarantined: 0,
                                first_hand_uid: None,
                                last_hand_uid: None,
                                rooms: Vec::new(),
                                hidden_seats: Default::default(),
                            });
                        }
                        if post_err.is_none() {
                            match crate::importer::finalize_import_summaries(
                                &mut db,
                                collected_sums,
                            ) {
                                Ok((sums_saved, _)) => job_bg.set_summaries_imported(sums_saved),
                                Err(e) => {
                                    post_err.get_or_insert_with(|| anyhow::anyhow!(e));
                                }
                            }
                        }
                        if let Some(err) = post_err {
                            cancel_upload(&mut db);
                            state_bg.update_cached_db_meta(
                                &db_path,
                                db.fast_live_hand_count(),
                                Some(db.db_snapshot_sig()),
                            );
                            return Err(err);
                        }
                        let r = db
                            .finish_streaming_upload(upload_id)
                            .map_err(|e| anyhow::anyhow!(e))?;
                        state_bg.update_cached_db_meta(
                            &db_path,
                            db.fast_live_hand_count(),
                            Some(db.db_snapshot_sig()),
                        );
                        Ok(r)
                    });
                let final_bytes = db_arc
                    .read()
                    .map(|db| db.fast_disk_bytes())
                    .unwrap_or_else(|_| dir_size_bytes(&db_path));
                match fin_res {
                    Ok(_) if aborted_by_cancel => job_bg.finish("cancelled", final_bytes, None),
                    Ok(receipt) => {
                        job_bg.report_hidden_seats(&receipt.hidden_seats);
                        job_bg.finish("done", final_bytes, None);
                    }
                    Err(e) => job_bg.finish("error", final_bytes, Some(e.to_string())),
                }
            }
            Ok((_, fast_deduped, fast_rooms)) => {
                // Cooperative cancel: finalize committed chunks cleanly without corrupting manifest/meta.
                let mut final_bytes = initial_size;
                if let Ok(mut db) = db_arc.write() {
                    if fast_deduped > 0 {
                        let _ = db.record_fast_deduped(upload_id, fast_deduped, &fast_rooms);
                    }
                    cancel_upload(&mut db);
                    state_bg.update_cached_db_meta(
                        &db_path,
                        db.fast_live_hand_count(),
                        Some(db.db_snapshot_sig()),
                    );
                    final_bytes = db.fast_disk_bytes();
                }
                job_bg.finish("cancelled", final_bytes, None);
            }
            Err(err) => {
                let mut final_bytes = initial_size;
                if let Ok(mut db) = db_arc.write() {
                    cancel_upload(&mut db);
                    state_bg.update_cached_db_meta(
                        &db_path,
                        db.fast_live_hand_count(),
                        Some(db.db_snapshot_sig()),
                    );
                    final_bytes = db.fast_disk_bytes();
                }
                job_bg.finish("error", final_bytes, Some(err.to_string()));
            }
        }
    });

    Ok(Json(StartImportResponse {
        job_id,
        status: "running".to_string(),
        path: resp_path,
        store_raw_text,
    }))
}

#[derive(Serialize)]
pub struct ListImportJobsResponse {
    pub jobs: Vec<ImportJobStatusDto>,
}

pub async fn list_import_jobs(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ListImportJobsResponse>> {
    Ok(Json(ListImportJobsResponse {
        jobs: state.import_jobs.list(),
    }))
}

pub async fn get_import_job(
    State(state): State<Arc<AppState>>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Json<ImportJobStatusDto>> {
    let job = state
        .import_jobs
        .get(&job_id)
        .ok_or_else(|| ApiError::not_found(format!("import job '{job_id}' not found")))?;
    Ok(Json(job.snapshot()))
}

#[derive(Serialize)]
pub struct CancelImportJobResponse {
    pub job_id: String,
    pub cancelling: bool,
    pub status: String,
}

pub async fn cancel_import_job(
    State(state): State<Arc<AppState>>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Json<CancelImportJobResponse>> {
    let job = state
        .import_jobs
        .get(&job_id)
        .ok_or_else(|| ApiError::not_found(format!("import job '{job_id}' not found")))?;
    let snap = job.snapshot();
    let is_running = snap.status == "running";
    if is_running {
        job.cancel.store(true, Ordering::Relaxed);
    }
    Ok(Json(CancelImportJobResponse {
        job_id,
        cancelling: is_running,
        status: snap.status,
    }))
}

// ============================================================================
// Uploads, Rollback, Compact, Quarantine
// ============================================================================

#[derive(Serialize)]
pub struct UploadDto {
    pub upload_id: u32,
    pub created_at: i64,
    pub source_path: String,
    pub rooms: Vec<String>,
    pub hands_parsed: u64,
    pub hands_inserted: u64,
    pub hands_deduped: u64,
    pub cards_merged: u64,
    pub hands_quarantined: u64,
    pub tombstoned: bool,
}

#[derive(Serialize)]
pub struct ListUploadsResponse {
    pub db_uuid: String,
    pub manifest_generation: u64,
    pub uploads: Vec<UploadDto>,
}

pub async fn list_uploads(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ListUploadsResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let (db_uuid, manifest_generation, uploads) = tokio::task::spawn_blocking(
        move || -> ApiResult<(String, u64, Vec<UploadDto>)> {
            let db = db_arc
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            let db_uuid = db.db_uuid().to_string();
            let manifest_generation = db.manifest_generation();
            let rows = db.list_uploads()?;
            let uploads = rows
                .into_iter()
                .map(|u| {
                    let rooms: Vec<String> = serde_json::from_str(&u.rooms_json).unwrap_or_default();
                    UploadDto {
                        upload_id: u.upload_id,
                        created_at: u.created_at,
                        source_path: strip_windows_unc_prefix_str(&u.source_path),
                        rooms,
                        hands_parsed: u.hands_parsed,
                        hands_inserted: u.hands_inserted,
                        hands_deduped: u.hands_deduped,
                        cards_merged: u.cards_merged,
                        hands_quarantined: u.hands_quarantined,
                        tombstoned: u.tombstoned,
                    }
                })
                .collect();
            Ok((db_uuid, manifest_generation, uploads))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(ListUploadsResponse {
        db_uuid,
        manifest_generation,
        uploads,
    }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct RollbackUploadRequest {
    pub expected_db_uuid: Option<String>,
    pub expected_generation: Option<u64>,
}

#[derive(Serialize)]
pub struct RollbackResponse {
    pub upload_id: u32,
    pub rolled_back: bool,
}

pub async fn rollback_upload(
    State(state): State<Arc<AppState>>,
    AxumPath(upload_id): AxumPath<u32>,
    body: axum::body::Bytes,
) -> ApiResult<Json<RollbackResponse>> {
    let req: RollbackUploadRequest = if body.is_empty() {
        RollbackUploadRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("invalid rollback request: {e}")))?
    };
    let expected_db_uuid = req
        .expected_db_uuid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expected_generation = req.expected_generation;

    let (db_path, db_arc) = state.active_db()?;
    let _mutation_guard = state.try_acquire_import_lock(&db_path)?;
    let state_cl = state.clone();
    let rolled_back = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let Some(ref exp_uuid) = expected_db_uuid else {
            return Err(ApiError::conflict(
                "rollback requires expected_db_uuid — reload uploads list and retry",
            ));
        };
        if exp_uuid != db.db_uuid() {
            return Err(ApiError::conflict(
                "активная база данных изменилась — список заливок устарел, обновите страницу",
            ));
        }
        if let Some(exp_gen) = expected_generation {
            if exp_gen != db.manifest_generation() {
                return Err(ApiError::conflict(
                    "состояние базы данных изменилось — обновите список заливок и повторите",
                ));
            }
        }
        let before_sig = db.db_snapshot_sig();
        let res = db.rollback_upload(upload_id);
        if res.is_ok() || db.db_snapshot_sig() != before_sig {
            let _ = db.checkpoint_meta_passive();
            state_cl.update_cached_db_meta(
                &db_path,
                db.fast_live_hand_count(),
                Some(db.db_snapshot_sig()),
            );
            let db_str = strip_windows_unc_prefix_str(&db_path.display().to_string());
            state_cl.invalidate_db_caches(&db_str);
            if let Ok(mut ic) = state_cl.inactive_db_cache.lock() {
                ic.remove(&db_path);
            }
        }
        res.map_err(ApiError::from)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(RollbackResponse {
        upload_id,
        rolled_back,
    }))
}

#[derive(Serialize)]
pub struct CompactResponse {
    pub segments_before: usize,
    pub segments_after: usize,
    pub hands_kept: u64,
    pub hands_purged: u64,
    pub overlays_kept: u64,
    pub overlays_purged: u64,
    pub duration_ms: f64,
}

pub async fn compact_database(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<CompactResponse>> {
    let (db_path, db_arc) = state.active_db()?;
    let _mutation_guard = state.try_acquire_import_lock(&db_path)?;
    let state_cl = state.clone();
    let db_path_str = strip_windows_unc_prefix_str(&db_path.display().to_string());
    let db_path_ic = db_path.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<CompactResponse> {
        let t0 = Instant::now();
        let (res, changed) = {
            let mut db = db_arc
                .write()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            let before_sig = db.db_snapshot_sig();
            let res = db.compact_segments();
            let changed = res.is_ok() || db.db_snapshot_sig() != before_sig;
            if changed {
                let _ = db.checkpoint_meta_passive();
                state_cl.update_cached_db_meta(
                    &db_path,
                    db.fast_live_hand_count(),
                    Some(db.db_snapshot_sig()),
                );
            }
            (res, changed)
        };
        if changed {
            state_cl.invalidate_db_caches(&db_path_str);
            if let Ok(mut ic) = state_cl.inactive_db_cache.lock() {
                ic.remove(&db_path_ic);
            }
        }
        let r = res?;
        Ok(CompactResponse {
            segments_before: r.segments_before,
            segments_after: r.segments_after,
            hands_kept: r.hands_kept,
            hands_purged: r.hands_purged,
            overlays_kept: r.overlays_kept,
            overlays_purged: r.overlays_purged,
            duration_ms: t0.elapsed().as_secs_f64() * 1000.0,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Serialize)]
pub struct StartCompactResponse {
    pub job_id: String,
    pub db_path: String,
}

#[derive(Serialize)]
pub struct ListCompactJobsResponse {
    pub jobs: Vec<crate::state::CompactJobStatusDto>,
}

#[derive(Serialize)]
pub struct CancelCompactJobResponse {
    pub job_id: String,
    pub cancelling: bool,
}

/// Start a non-blocking, cancellable background compaction job with live progress.
/// Heavy segment reading runs under short per-segment read locks and zstd compression runs OFF
/// all DB locks, so popups, research, and the hand viewer remain fully responsive during compaction!
pub async fn start_compact_job(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<StartCompactResponse>> {
    let (db_path, db_arc) = state.active_db()?;
    let mutation_guard = state.try_acquire_import_lock(&db_path)?;
    let clean_db_path = strip_windows_unc_prefix_str(&db_path.display().to_string());
    let db_name = db_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| clean_db_path.clone());

    let (segments_before, hands_total, needs_ev_backfill, disk_bytes_before) = {
        let db_arc_cl = Arc::clone(&db_arc);
        let db_path_cl = db_path.clone();
        let state_cl = Arc::clone(&state);
        let clean_db_path_cl = clean_db_path.clone();
        tokio::task::spawn_blocking(move || -> ApiResult<(usize, u64, bool, u64)> {
            let (is_ro, active_up, needs_recover, needs_retry) = {
                let db = db_arc_cl
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                (
                    db.is_read_only(),
                    db.has_active_uploads(),
                    db.has_compaction_dedup_pending(),
                    db.has_pending_finishes() && !db.has_active_uploads(),
                )
            };
            if is_ro {
                return Err(pd_storage::StorageError::ReadOnly.into());
            }
            if active_up {
                return Err(pd_storage::StorageError::Busy(
                    "cannot compact segments while an import is in progress".into(),
                )
                .into());
            }
            if needs_recover {
                let (rec_res, changed) = {
                    let mut db = db_arc_cl
                        .write()
                        .map_err(|_| ApiError::internal("db lock poisoned"))?;
                    let before_sig = db.db_snapshot_sig();
                    let rec_res = db.recover_pending_compaction();
                    let changed = rec_res.as_ref().is_ok_and(|&r| r)
                        || db.db_snapshot_sig() != before_sig;
                    if changed {
                        let _ = db.checkpoint_meta_passive();
                        state_cl.update_cached_db_meta(
                            &db_path_cl,
                            db.fast_live_hand_count(),
                            Some(db.db_snapshot_sig()),
                        );
                    }
                    (rec_res, changed)
                };
                if changed {
                    state_cl.invalidate_db_caches(&clean_db_path_cl);
                    if let Ok(mut ic) = state_cl.inactive_db_cache.lock() {
                        ic.remove(&db_path_cl);
                    }
                }
                rec_res?;
            }
            if needs_retry {
                let mut db = db_arc_cl
                    .write()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                db.retry_pending_finishes()?;
            }
            let (segs, hands, needs_ev) = {
                let db = db_arc_cl
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                db.ensure_ready_for_compaction_plan()?;
                (
                    db.segments().len(),
                    db.fast_live_hand_count(),
                    db.has_ev_overlay_backfill_pending(),
                )
            };
            let disk = pd_storage::estimate_dir_disk_bytes_fast_for_path(&db_path_cl);
            Ok((segs, hands, needs_ev, disk))
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??
    };

    if state.is_shutting_down() {
        return Err(ApiError::conflict(
            "Приложение завершает работу — компакция отменена.",
        ));
    }

    let job = state.compact_jobs.create_job(
        clean_db_path.clone(),
        db_name,
        segments_before,
        hands_total,
        disk_bytes_before,
    );
    if needs_ev_backfill {
        job.update(|s| {
            s.phase = "backfilling_ev".to_string();
        });
    }
    let job_id = job.job_id.clone();
    let job_bg = Arc::clone(&job);
    let state_bg = Arc::clone(&state);
    let db_path_bg = db_path.clone();

    tokio::task::spawn_blocking(move || {
        let _guard = mutation_guard; // Held until compaction finishes, cancels, or errors
        let cancel = Arc::clone(&job_bg.cancel);

        let mark_cancelled = |job_h: &crate::state::CompactJobHandle, disk_before: u64| {
            let elapsed = job_h.started_at.elapsed().as_secs_f64();
            job_h.update(|s| {
                s.status = "cancelled".to_string();
                s.phase = "cancelled".to_string();
                s.elapsed_sec = elapsed;
                s.eta_sec = None;
                s.disk_bytes_after = disk_before;
            });
        };

        let mark_error = |job_h: &crate::state::CompactJobHandle, msg: String| {
            let elapsed = job_h.started_at.elapsed().as_secs_f64();
            job_h.update(|s| {
                s.status = "error".to_string();
                s.phase = "error".to_string();
                s.elapsed_sec = elapsed;
                s.eta_sec = None;
                s.error = Some(msg);
            });
        };

        let backfill_needed_now = {
            match db_arc.read() {
                Ok(g) => g.has_ev_overlay_backfill_pending(),
                Err(_) => {
                    mark_error(&job_bg, "db lock poisoned".to_string());
                    return;
                }
            }
        };
        if backfill_needed_now {
            job_bg.update(|s| {
                s.phase = "backfilling_ev".to_string();
            });
            let (bf_res, bf_changed) = match db_arc.write() {
                Ok(mut db) => {
                    let before_sig = db.db_snapshot_sig();
                    let res = db.backfill_missing_ev_overlays_cancellable(true, Some(&cancel));
                    let changed = res.is_ok() || db.db_snapshot_sig() != before_sig;
                    if changed {
                        let _ = db.checkpoint_meta_passive();
                        state_bg.update_cached_db_meta(
                            &db_path_bg,
                            db.fast_live_hand_count(),
                            Some(db.db_snapshot_sig()),
                        );
                    }
                    (res, changed)
                }
                Err(_) => {
                    mark_error(&job_bg, "db lock poisoned".to_string());
                    return;
                }
            };
            if bf_changed {
                state_bg.invalidate_db_caches(&strip_windows_unc_prefix_str(
                    &db_path_bg.display().to_string(),
                ));
                if let Ok(mut ic) = state_bg.inactive_db_cache.lock() {
                    ic.remove(&db_path_bg);
                }
            }
            match bf_res {
                Ok(_) => {}
                Err(pd_storage::StorageError::Cancelled) => {
                    mark_cancelled(&job_bg, disk_bytes_before);
                    return;
                }
                Err(e) => {
                    mark_error(&job_bg, e.to_string());
                    return;
                }
            }
            if cancel.load(Ordering::Relaxed) {
                mark_cancelled(&job_bg, disk_bytes_before);
                return;
            }
        }

        let mut plan = {
            let db = match db_arc.read() {
                Ok(g) => g,
                Err(_) => {
                    mark_error(&job_bg, "db lock poisoned".to_string());
                    return;
                }
            };
            match db.begin_compaction_plan() {
                Ok(p) => p,
                Err(e) => {
                    mark_error(&job_bg, e.to_string());
                    return;
                }
            }
        };
        job_bg.update(|s| {
            s.phase = "repacking".to_string();
            s.segments_total = plan.segments_before;
            s.hands_total = plan.hands_total;
        });

        let mut batch = pd_storage::CompactionBatch::new(&plan);
        let seg_ids = plan.old_seg_ids.clone();

        for seg_id in seg_ids {
            let mut local_idx = 0usize;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    batch.cleanup_staged();
                    mark_cancelled(&job_bg, disk_bytes_before);
                    return;
                }
                let step_res = {
                    let db = match db_arc.read() {
                        Ok(g) => g,
                        Err(_) => {
                            batch.cleanup_staged();
                            mark_error(&job_bg, "db lock poisoned".to_string());
                            return;
                        }
                    };
                    let mut on_prog = |p: pd_storage::CompactionProgress| {
                        job_bg.update(|s| {
                            s.phase = "repacking".to_string();
                            s.segments_done = p.segments_done;
                            s.segments_total = p.segments_total;
                            s.hands_done = p.hands_done;
                            s.hands_total = p.hands_total;
                            s.hands_kept = p.hands_kept;
                            s.hands_purged = p.hands_purged;
                        });
                    };
                    db.compact_plan_segment(
                        &mut plan,
                        &mut batch,
                        seg_id,
                        &mut local_idx,
                        &cancel,
                        &mut on_prog,
                    )
                };
                // `db_arc.read()` is released here! Heavy compression runs OFF all DB locks.
                match step_res {
                    Ok(pd_storage::CompactSegmentStep::SegmentDone) => break,
                    Ok(pd_storage::CompactSegmentStep::NeedFlush(ready)) => {
                        job_bg.update(|s| {
                            s.phase = "flushing".to_string();
                        });
                        if let Err(e) = batch.finish_ready_writer(ready) {
                            batch.cleanup_staged();
                            mark_error(&job_bg, e.to_string());
                            return;
                        }
                        job_bg.update(|s| {
                            s.phase = "repacking".to_string();
                            s.segments_after = batch.new_seg_ids.len();
                        });
                    }
                    Err(pd_storage::StorageError::Cancelled) => {
                        batch.cleanup_staged();
                        mark_cancelled(&job_bg, disk_bytes_before);
                        return;
                    }
                    Err(e) => {
                        batch.cleanup_staged();
                        mark_error(&job_bg, e.to_string());
                        return;
                    }
                }
            }
        }

        if cancel.load(Ordering::Relaxed) {
            batch.cleanup_staged();
            mark_cancelled(&job_bg, disk_bytes_before);
            return;
        }

        if let Some(final_writer) = batch.take_final_writer() {
            job_bg.update(|s| {
                s.phase = "flushing".to_string();
            });
            if let Err(e) = batch.finish_ready_writer(final_writer) {
                batch.cleanup_staged();
                mark_error(&job_bg, e.to_string());
                return;
            }
        }

        if cancel.load(Ordering::Relaxed) {
            batch.cleanup_staged();
            mark_cancelled(&job_bg, disk_bytes_before);
            return;
        }

        // Atomic short write-lock commit: rewrite dedup.idx + manifest.json + swap segments
        job_bg.update(|s| {
            s.phase = "indexing".to_string();
            s.segments_after = batch.new_seg_ids.len();
        });
        let (commit_res, commit_changed) = {
            let mut db = match db_arc.write() {
                Ok(g) => g,
                Err(_) => {
                    batch.cleanup_staged();
                    mark_error(&job_bg, "db lock poisoned".to_string());
                    return;
                }
            };
            let before_sig = db.db_snapshot_sig();
            let res = db.commit_compaction(&plan, batch);
            let changed = res.is_ok() || db.db_snapshot_sig() != before_sig;
            if changed {
                let _ = db.checkpoint_meta_passive();
                state_bg.update_cached_db_meta(
                    &db_path_bg,
                    db.fast_live_hand_count(),
                    Some(db.db_snapshot_sig()),
                );
            }
            (res, changed)
        };
        if commit_changed {
            state_bg.invalidate_db_caches(&strip_windows_unc_prefix_str(
                &db_path_bg.display().to_string(),
            ));
            if let Ok(mut ic) = state_bg.inactive_db_cache.lock() {
                ic.remove(&db_path_bg);
            }
        }

        let (report, old_dirs) = match commit_res {
            Ok(v) => v,
            Err(e) => {
                mark_error(&job_bg, e.to_string());
                return;
            }
        };

        // Remove old segment directories OFF the DB lock with live cleanup progress
        let total_cleanup = old_dirs.len();
        job_bg.update(|s| {
            s.phase = "cleanup".to_string();
            s.segments_after = report.segments_after;
            s.hands_kept = report.hands_kept;
            s.hands_purged = report.hands_purged;
            s.overlays_kept = report.overlays_kept;
            s.overlays_purged = report.overlays_purged;
            s.cleanup_total = total_cleanup;
            s.cleanup_done = 0;
        });

        for (idx, dir) in old_dirs.into_iter().enumerate() {
            if dir.exists() {
                let _ = std::fs::remove_dir_all(&dir);
            }
            if ((idx + 1) & 3) == 0 || idx + 1 == total_cleanup {
                job_bg.update(|s| {
                    s.cleanup_done = idx + 1;
                });
            }
        }

        let disk_after = pd_storage::estimate_dir_disk_bytes_fast_for_path(&db_path_bg);
        let elapsed = job_bg.started_at.elapsed().as_secs_f64();
        let hps = if elapsed > 0.001 {
            plan.hands_total as f64 / elapsed
        } else {
            0.0
        };
        job_bg.update(|s| {
            s.status = "done".to_string();
            s.phase = "done".to_string();
            s.segments_done = report.segments_before;
            s.segments_total = report.segments_before;
            s.segments_after = report.segments_after;
            s.hands_done = plan.hands_total;
            s.hands_kept = report.hands_kept;
            s.hands_purged = report.hands_purged;
            s.overlays_kept = report.overlays_kept;
            s.overlays_purged = report.overlays_purged;
            s.cleanup_done = total_cleanup;
            s.cleanup_total = total_cleanup;
            s.disk_bytes_after = disk_after;
            s.elapsed_sec = elapsed;
            s.hands_per_sec = hps;
            s.eta_sec = Some(0.0);
        });
    });

    Ok(Json(StartCompactResponse {
        job_id,
        db_path: clean_db_path,
    }))
}

pub async fn list_compact_jobs(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ListCompactJobsResponse>> {
    Ok(Json(ListCompactJobsResponse {
        jobs: state.compact_jobs.list(),
    }))
}

pub async fn get_compact_job(
    State(state): State<Arc<AppState>>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Json<crate::state::CompactJobStatusDto>> {
    let job = state
        .compact_jobs
        .get(&job_id)
        .ok_or_else(|| ApiError::not_found(format!("compact job '{job_id}' not found")))?;
    Ok(Json(job.snapshot()))
}

pub async fn cancel_compact_job(
    State(state): State<Arc<AppState>>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Json<CancelCompactJobResponse>> {
    let job = state
        .compact_jobs
        .get(&job_id)
        .ok_or_else(|| ApiError::not_found(format!("compact job '{job_id}' not found")))?;
    let snap = job.snapshot();
    let is_running = snap.status == "running" && snap.phase != "indexing" && snap.phase != "cleanup";
    if is_running {
        job.cancel.store(true, Ordering::Relaxed);
    }
    Ok(Json(CancelCompactJobResponse {
        job_id,
        cancelling: is_running,
    }))
}

#[derive(Deserialize)]
pub struct QuarantineQuery {
    pub upload_id: Option<u32>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Serialize)]
pub struct QuarantineResponse {
    pub total_live_quarantined: u64,
    pub items: Vec<pd_storage::QuarantineRecord>,
}

pub async fn list_quarantine(
    State(state): State<Arc<AppState>>,
    Query(q): Query<QuarantineQuery>,
) -> ApiResult<Json<QuarantineResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let limit = q.limit.unwrap_or(100).clamp(1, 2000);
    let offset = q.offset.unwrap_or(0);
    let upload_id = q.upload_id;

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<QuarantineResponse> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let total_live_quarantined = db.count_quarantine()?;
        let items = db.list_quarantine(upload_id, limit, offset)?;
        Ok(QuarantineResponse {
            total_live_quarantined,
            items,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// Native OS Explorer Folder / File Picker Dialogs (`POST /api/dialogs/*`)
// ============================================================================

#[derive(Deserialize, Default)]
pub struct PickFolderRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub initial_dir: Option<String>,
}

#[derive(Serialize)]
pub struct PickFolderResponse {
    pub cancelled: bool,
    pub path: Option<String>,
}

#[derive(Deserialize, Clone)]
pub struct FileFilterSpec {
    pub name: String,
    pub extensions: Vec<String>,
}

#[derive(Deserialize, Default)]
pub struct PickFilesRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub initial_dir: Option<String>,
    #[serde(default = "default_true")]
    pub multiple: bool,
    #[serde(default)]
    pub filters: Vec<FileFilterSpec>,
}

#[derive(Serialize)]
pub struct PickFilesResponse {
    pub cancelled: bool,
    pub paths: Vec<String>,
}

pub async fn dialog_pick_folder(
    body: Option<Json<PickFolderRequest>>,
) -> ApiResult<Json<PickFolderResponse>> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let resp = tokio::task::spawn_blocking(move || -> PickFolderResponse {
        #[cfg(windows)]
        {
            let mut dlg = rfd::FileDialog::new();
            if let Some(ref title) = req.title {
                if !title.trim().is_empty() {
                    dlg = dlg.set_title(title.trim());
                }
            }
            if let Some(ref dir) = req.initial_dir {
                let p = PathBuf::from(dir.trim());
                if p.is_dir() {
                    dlg = dlg.set_directory(p);
                }
            }
            match dlg.pick_folder() {
                Some(p) => PickFolderResponse {
                    cancelled: false,
                    path: Some(strip_windows_unc_prefix_str(&p.display().to_string())),
                },
                None => PickFolderResponse {
                    cancelled: true,
                    path: None,
                },
            }
        }
        #[cfg(not(windows))]
        {
            let _ = req;
            PickFolderResponse {
                cancelled: true,
                path: None,
            }
        }
    })
    .await
    .map_err(|e| ApiError::internal(format!("dialog thread error: {e}")))?;

    Ok(Json(resp))
}

pub async fn dialog_pick_files(
    body: Option<Json<PickFilesRequest>>,
) -> ApiResult<Json<PickFilesResponse>> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let resp = tokio::task::spawn_blocking(move || -> PickFilesResponse {
        #[cfg(windows)]
        {
            let mut dlg = rfd::FileDialog::new();
            if let Some(ref title) = req.title {
                if !title.trim().is_empty() {
                    dlg = dlg.set_title(title.trim());
                }
            }
            if let Some(ref dir) = req.initial_dir {
                let p = PathBuf::from(dir.trim());
                if p.is_dir() {
                    dlg = dlg.set_directory(p);
                }
            }
            for flt in &req.filters {
                let exts: Vec<&str> = flt
                    .extensions
                    .iter()
                    .map(|s| s.trim().trim_start_matches('.'))
                    .filter(|s| !s.is_empty())
                    .collect();
                if !exts.is_empty() {
                    dlg = dlg.add_filter(&flt.name, &exts);
                }
            }
            let picked: Option<Vec<PathBuf>> = if req.multiple {
                dlg.pick_files()
            } else {
                dlg.pick_file().map(|p| vec![p])
            };
            match picked {
                Some(list) if !list.is_empty() => PickFilesResponse {
                    cancelled: false,
                    paths: list
                        .into_iter()
                        .map(|p| strip_windows_unc_prefix_str(&p.display().to_string()))
                        .collect(),
                },
                _ => PickFilesResponse {
                    cancelled: true,
                    paths: Vec::new(),
                },
            }
        }
        #[cfg(not(windows))]
        {
            let _ = req;
            PickFilesResponse {
                cancelled: true,
                paths: Vec::new(),
            }
        }
    })
    .await
    .map_err(|e| ApiError::internal(format!("dialog thread error: {e}")))?;

    Ok(Json(resp))
}

#[derive(Deserialize, Default)]
pub struct SaveFileRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub initial_dir: Option<String>,
    #[serde(default)]
    pub default_name: Option<String>,
    #[serde(default)]
    pub filters: Vec<FileFilterSpec>,
}

#[derive(Serialize)]
pub struct SaveFileResponse {
    pub cancelled: bool,
    pub path: Option<String>,
}

pub async fn dialog_save_file(
    State(state): State<Arc<AppState>>,
    body: Option<Json<SaveFileRequest>>,
) -> ApiResult<Json<SaveFileResponse>> {
    // Web browser sessions have no native desktop window host: fall back immediately so the browser
    // downloads the Blob client-side instead of blocking behind an unseen OS Save dialog.
    if state.window_host().is_none() {
        return Ok(Json(SaveFileResponse {
            cancelled: false,
            path: None,
        }));
    }
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let resp = tokio::task::spawn_blocking(move || -> SaveFileResponse {
        #[cfg(windows)]
        {
            let mut dlg = rfd::FileDialog::new();
            if let Some(ref title) = req.title {
                if !title.trim().is_empty() {
                    dlg = dlg.set_title(title.trim());
                }
            }
            if let Some(ref dir) = req.initial_dir {
                let p = PathBuf::from(dir.trim());
                if p.is_dir() {
                    dlg = dlg.set_directory(p);
                }
            }
            if let Some(ref fname) = req.default_name {
                if !fname.trim().is_empty() {
                    dlg = dlg.set_file_name(fname.trim());
                }
            }
            for flt in &req.filters {
                let exts: Vec<&str> = flt
                    .extensions
                    .iter()
                    .map(|s| s.trim().trim_start_matches('.'))
                    .filter(|s| !s.is_empty())
                    .collect();
                if !exts.is_empty() {
                    dlg = dlg.add_filter(&flt.name, &exts);
                }
            }
            match dlg.save_file() {
                Some(p) => SaveFileResponse {
                    cancelled: false,
                    path: Some(strip_windows_unc_prefix_str(&p.display().to_string())),
                },
                None => SaveFileResponse {
                    cancelled: true,
                    path: None,
                },
            }
        }
        #[cfg(not(windows))]
        {
            let _ = req;
            SaveFileResponse {
                cancelled: true,
                path: None,
            }
        }
    })
    .await
    .map_err(|e| ApiError::internal(format!("dialog thread error: {e}")))?;

    Ok(Json(resp))
}

// ============================================================================
// Portable Config Export / Import (`.pdpack.json`)
// ============================================================================

pub const PORTABLE_PACK_FORMAT: &str = "hand2note5-pack-v1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PortablePopupEntry {
    pub name: String,
    pub source: String,
    #[serde(default)]
    pub theme_json: String,
    pub layout: pd_h2n::ImportedPopup,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PortableCustomStatEntry {
    pub stat_id: String,
    pub name: String,
    #[serde(default)]
    pub category: String,
    pub spec_json: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PortableResearchPresetEntry {
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub script_path: String,
    #[serde(default)]
    pub params_json: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub folder: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PortableAliasEntry {
    pub name: String,
    pub members_json: String,
    #[serde(default)]
    pub folder: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PortableConfigPack {
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    pub exported_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_name: Option<String>,
    #[serde(default)]
    pub popups: Vec<PortablePopupEntry>,
    #[serde(default)]
    pub custom_stats: Vec<PortableCustomStatEntry>,
    #[serde(default)]
    pub research_presets: Vec<PortableResearchPresetEntry>,
    #[serde(default)]
    pub aliases: Vec<PortableAliasEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizing_buckets: Option<crate::state::SizingBucketsConfig>,
}

#[derive(Deserialize, Default)]
pub struct ExportConfigRequest {
    #[serde(default)]
    pub popup_ids: Option<Vec<i64>>,
    #[serde(default = "default_true")]
    pub include_all_popups: bool,
    #[serde(default = "default_true")]
    pub include_custom_stats: bool,
    /// When exporting specific popup(s) with `include_custom_stats: false`, automatically bundle
    /// all custom stats (and their transitive expression dependencies) referenced by those popups.
    #[serde(default = "default_true")]
    pub auto_include_popup_custom_stats: bool,
    #[serde(default = "default_true")]
    pub include_sizing_buckets: bool,
    #[serde(default = "default_true")]
    pub include_research_presets: bool,
    #[serde(default)]
    pub preset_ids: Option<Vec<i64>>,
    #[serde(default = "default_true")]
    pub include_aliases: bool,
    #[serde(default)]
    pub alias_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub pack_name: Option<String>,
    #[serde(default)]
    pub output_path: Option<String>,
}

#[derive(Serialize)]
pub struct ExportConfigResponse {
    pub format: &'static str,
    pub output_path: Option<String>,
    pub bytes_written: usize,
    pub popups_count: usize,
    pub custom_stats_count: usize,
    pub research_presets_count: usize,
    pub aliases_count: usize,
    pub has_sizing_buckets: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pack: Option<PortableConfigPack>,
}

fn collect_popup_referenced_stat_keys(
    popup: &pd_h2n::ImportedPopup,
    out: &mut std::collections::HashSet<String>,
) {
    for page in &popup.pages {
        for cell in &page.cells {
            match &cell.content {
                pd_h2n::ImportedCellKind::BoundStat { stat_key, .. } => {
                    let k = stat_key.trim();
                    if !k.is_empty() {
                        out.insert(k.to_ascii_lowercase());
                    }
                }
                pd_h2n::ImportedCellKind::Derived { spec } => match spec {
                    pd_h2n::DerivedCellSpec::Argmin { binds, .. }
                    | pd_h2n::DerivedCellSpec::Sum { binds } => {
                        for b in binds {
                            let k = b.trim();
                            if !k.is_empty() {
                                out.insert(k.to_ascii_lowercase());
                            }
                        }
                    }
                    pd_h2n::DerivedCellSpec::Score { terms, .. } => {
                        for t in terms {
                            for b in &t.binds {
                                let k = b.trim();
                                if !k.is_empty() {
                                    out.insert(k.to_ascii_lowercase());
                                }
                            }
                            if let Some(ref p) = t.presence {
                                let k = p.trim();
                                if !k.is_empty() {
                                    out.insert(k.to_ascii_lowercase());
                                }
                            }
                        }
                    }
                },
                pd_h2n::ImportedCellKind::ExpressionStat {
                    formula: Some(f),
                    ..
                }
                | pd_h2n::ImportedCellKind::Badge {
                    formula: Some(f),
                    ..
                } => {
                    if let Ok(parsed) = pd_stats::ExpressionStatDef::parse("_export_ref", f) {
                        if let Ok(refs) = parsed.referenced_stat_ids() {
                            for rid in refs {
                                let k = rid.trim().to_ascii_lowercase();
                                if !k.is_empty() {
                                    out.insert(k);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for expr in popup.expressions.values() {
        if let Ok(parsed) =
            pd_stats::ExpressionStatDef::parse("_export_ref", &expr.expression.formula)
        {
            if let Ok(refs) = parsed.referenced_stat_ids() {
                for rid in refs {
                    let k = rid.trim().to_ascii_lowercase();
                    if !k.is_empty() {
                        out.insert(k);
                    }
                }
            }
        }
    }
}

pub(crate) fn build_portable_pack(
    state: &AppState,
    req: &ExportConfigRequest,
) -> ApiResult<PortableConfigPack> {
    let sizing = if req.include_sizing_buckets {
        Some(state.sizing_buckets())
    } else {
        None
    };

    let (popups, custom_stats, research_presets, aliases) = {
        let cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;

        let mut out_popups = Vec::new();
        let target_ids: Vec<i64> = if let Some(ref ids) = req.popup_ids {
            ids.clone()
        } else if req.include_all_popups {
            cfg.list_popup_summaries()?
                .into_iter()
                .map(|s| s.popup_id)
                .collect()
        } else {
            Vec::new()
        };

        for pid in target_ids {
            if let Some(rec) = cfg.get_popup(pid)? {
                if let Ok(mut layout) =
                    serde_json::from_str::<pd_h2n::ImportedPopup>(&rec.layout_json)
                {
                    crate::state::sanitize_imported_popup(&mut layout);
                    out_popups.push(PortablePopupEntry {
                        name: crate::dto::strip_nul(&rec.name),
                        source: rec.source,
                        theme_json: rec.theme_json,
                        layout,
                    });
                }
            }
        }

        let out_presets: Vec<PortableResearchPresetEntry> =
            if req.include_research_presets || req.preset_ids.is_some() {
                let all_presets = cfg.list_script_presets(None)?;
                let filter_set: Option<std::collections::HashSet<i64>> = req
                    .preset_ids
                    .as_ref()
                    .map(|ids| ids.iter().copied().collect());
                all_presets
                    .into_iter()
                    .filter(|p| filter_set.as_ref().is_none_or(|set| set.contains(&p.preset_id)))
                    .map(|p| {
                        // Ensure portable `.py` script presets created locally carry embedded Python source,
                        // NEVER reading arbitrary non-.py files or presets flagged as imported from another pack,
                        // and never exporting raw host filesystem paths.
                        let mut params_json = p.params_json;
                        let mut export_script_path = String::new();
                        if p.kind == "script" && !p.script_path.trim().is_empty() {
                            if let Ok(mut pv) = serde_json::from_str::<serde_json::Value>(&params_json) {
                                let imported = pv
                                    .get("imported_from_pack")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                let already_has = pv
                                    .get("script_code")
                                    .and_then(|v| v.as_str())
                                    .is_some_and(|s| !s.trim().is_empty());
                                let sp = Path::new(p.script_path.trim());
                                let is_py = sp
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .is_some_and(|e| e.eq_ignore_ascii_case("py"));
                                if !imported && !already_has && is_py {
                                    if let Ok(meta) = std::fs::symlink_metadata(sp) {
                                        if meta.is_file()
                                            && !meta.file_type().is_symlink()
                                            && meta.len() <= 512 * 1024
                                        {
                                            if let Ok(code) = std::fs::read_to_string(sp) {
                                                if let Some(obj) = pv.as_object_mut() {
                                                    obj.insert(
                                                        "script_code".to_string(),
                                                        serde_json::Value::String(code),
                                                    );
                                                    if let Ok(ser) = serde_json::to_string(&pv) {
                                                        params_json = ser;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Some(fname) = sp.file_name().and_then(|n| n.to_str()) {
                                    if is_py && !imported {
                                        export_script_path = fname.to_string();
                                    }
                                }
                            }
                        } else if p.kind != "script" {
                            export_script_path = p.script_path;
                        }
                        PortableResearchPresetEntry {
                            name: p.name,
                            kind: p.kind,
                            script_path: export_script_path,
                            params_json,
                            description: p.description,
                            folder: p.folder,
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };

        let out_stats: Vec<PortableCustomStatEntry> = if req.include_custom_stats {
            cfg.list_custom_stats(None)?
                .into_iter()
                .map(|s| PortableCustomStatEntry {
                    stat_id: s.stat_id,
                    name: s.name,
                    category: s.category,
                    spec_json: s.spec_json,
                })
                .collect()
        } else if req.auto_include_popup_custom_stats
            && (!out_popups.is_empty() || !out_presets.is_empty())
        {
            let mut needed = std::collections::HashSet::<String>::new();
            for p in &out_popups {
                collect_popup_referenced_stat_keys(&p.layout, &mut needed);
            }
            for pr in &out_presets {
                if pr.kind == "compare_matrix" {
                    if let Ok(pv) = serde_json::from_str::<serde_json::Value>(&pr.params_json) {
                        if let Some(arr) = pv.get("stats").and_then(|v| v.as_array()) {
                            for item in arr {
                                let sid_opt = item.as_str().or_else(|| {
                                    item.get("stat_id")
                                        .or_else(|| item.get("statId"))
                                        .or_else(|| item.get("id"))
                                        .and_then(|v| v.as_str())
                                });
                                if let Some(sid) = sid_opt {
                                    let k = sid.trim().to_ascii_lowercase();
                                    if !k.is_empty() {
                                        needed.insert(k);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if needed.is_empty() {
                Vec::new()
            } else {
                let all_custom = cfg.list_custom_stats(None)?;
                let by_lower: std::collections::HashMap<String, usize> = all_custom
                    .iter()
                    .enumerate()
                    .map(|(i, s)| (s.stat_id.to_ascii_lowercase(), i))
                    .collect();
                let mut included_idx = std::collections::BTreeSet::<usize>::new();
                let mut queue: std::collections::VecDeque<String> = needed.into_iter().collect();
                while let Some(key) = queue.pop_front() {
                    let Some(&idx) = by_lower.get(&key) else {
                        continue;
                    };
                    if !included_idx.insert(idx) {
                        continue;
                    }
                    if let Ok(val) =
                        serde_json::from_str::<serde_json::Value>(&all_custom[idx].spec_json)
                    {
                        let formula_opt = val
                            .get("formula")
                            .and_then(|v| v.as_str())
                            .or_else(|| {
                                val.get("expression")
                                    .and_then(|e| e.get("formula"))
                                    .and_then(|v| v.as_str())
                            });
                        if let Some(formula) = formula_opt {
                            if let Ok(expr) = pd_stats::ExpressionStatDef::parse(
                                all_custom[idx].stat_id.clone(),
                                formula.to_string(),
                            ) {
                                if let Ok(deps) = expr.referenced_stat_ids() {
                                    for d in deps {
                                        let dk = d.trim().to_ascii_lowercase();
                                        if !dk.is_empty() {
                                            queue.push_back(dk);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                included_idx
                    .into_iter()
                    .map(|i| {
                        let s = &all_custom[i];
                        PortableCustomStatEntry {
                            stat_id: s.stat_id.clone(),
                            name: s.name.clone(),
                            category: s.category.clone(),
                            spec_json: s.spec_json.clone(),
                        }
                    })
                    .collect()
            }
        } else {
            Vec::new()
        };

        let out_aliases: Vec<PortableAliasEntry> =
            if req.include_aliases || req.alias_ids.is_some() {
                let all_aliases = cfg.list_aliases()?;
                let filter_set: Option<std::collections::HashSet<i64>> = req
                    .alias_ids
                    .as_ref()
                    .map(|ids| ids.iter().copied().collect());
                all_aliases
                    .into_iter()
                    .filter(|a| filter_set.as_ref().is_none_or(|set| set.contains(&a.alias_id)))
                    .map(|a| PortableAliasEntry {
                        name: a.name,
                        members_json: a.members_json,
                        folder: a.folder,
                    })
                    .collect()
            } else {
                Vec::new()
            };

        (out_popups, out_stats, out_presets, out_aliases)
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    Ok(PortableConfigPack {
        format: PORTABLE_PACK_FORMAT.to_string(),
        app: Some("Bulochka-h5".to_string()),
        exported_at: now,
        pack_name: req.pack_name.clone().filter(|s| !s.trim().is_empty()),
        popups,
        custom_stats,
        research_presets,
        aliases,
        sizing_buckets: sizing,
    })
}

pub async fn export_config_pack(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ExportConfigRequest>,
) -> ApiResult<Json<ExportConfigResponse>> {
    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<ExportConfigResponse> {
        let pack = build_portable_pack(&state_cl, &req)?;

        let popups_count = pack.popups.len();
        let custom_stats_count = pack.custom_stats.len();
        let research_presets_count = pack.research_presets.len();
        let aliases_count = pack.aliases.len();
        let has_sizing_buckets = pack.sizing_buckets.is_some();
        let pretty = serde_json::to_vec_pretty(&pack)?;
        let bytes_written = pretty.len();

        let (output_path, inline_pack) = if let Some(ref p_str) = req.output_path {
            let trimmed = p_str.trim();
            if trimmed.is_empty() {
                (None, Some(pack))
            } else {
                let pb = PathBuf::from(trimmed);
                if let Some(parent) = pb.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            ApiError::internal(format!("cannot create export dir: {e}"))
                        })?;
                    }
                }
                std::fs::write(&pb, &pretty).map_err(|e| {
                    ApiError::internal(format!("cannot write export pack '{}': {e}", pb.display()))
                })?;
                (
                    Some(strip_windows_unc_prefix_str(&pb.display().to_string())),
                    None,
                )
            }
        } else {
            (None, Some(pack))
        };

        Ok(ExportConfigResponse {
            format: PORTABLE_PACK_FORMAT,
            output_path,
            bytes_written,
            popups_count,
            custom_stats_count,
            research_presets_count,
            aliases_count,
            has_sizing_buckets,
            pack: inline_pack,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PopupConflictPolicy {
    #[default]
    Overwrite,
    Rename,
    Skip,
}

pub(crate) enum PopupImportOutcome {
    Created(pd_storage::PopupRecord),
    Updated(pd_storage::PopupRecord),
    Renamed(pd_storage::PopupRecord),
    Skipped(String),
}

/// Saves an imported popup cleanly under the requested collision policy (`Overwrite`, `Rename`, or `Skip`)
/// without silent data loss when `Rename` or `Skip` is chosen.
pub(crate) fn save_imported_popup_with_policy(
    cfg: &mut pd_storage::GlobalConfigStore,
    base_name: &str,
    source: &str,
    layout: &mut pd_h2n::ImportedPopup,
    theme_json: &str,
    policy: PopupConflictPolicy,
) -> ApiResult<PopupImportOutcome> {
    let clean = crate::dto::strip_nul(base_name).trim().to_string();
    let base = if clean.is_empty() {
        let fallback = crate::dto::strip_nul(&layout.name).trim().to_string();
        if fallback.is_empty() {
            "Imported Popup".to_string()
        } else {
            fallback
        }
    } else {
        clean
    };

    if cfg.get_popup_by_name(&base)?.is_none() {
        layout.name = base.clone();
        let layout_json = serde_json::to_string(layout)?;
        let rec = cfg.create_popup(&base, source, &layout_json, theme_json)?;
        return Ok(PopupImportOutcome::Created(rec));
    }

    match policy {
        PopupConflictPolicy::Overwrite => {
            layout.name = base.clone();
            let layout_json = serde_json::to_string(layout)?;
            let rec = cfg.upsert_popup(&base, source, &layout_json, theme_json)?;
            Ok(PopupImportOutcome::Updated(rec))
        }
        PopupConflictPolicy::Rename => {
            let mut idx = 2usize;
            let mut candidate = format!("{base} ({idx})");
            while cfg.get_popup_by_name(&candidate)?.is_some() {
                idx += 1;
                candidate = format!("{base} ({idx})");
            }
            layout.name = candidate.clone();
            let layout_json = serde_json::to_string(layout)?;
            let rec = cfg.create_popup(&candidate, source, &layout_json, theme_json)?;
            Ok(PopupImportOutcome::Renamed(rec))
        }
        PopupConflictPolicy::Skip => Ok(PopupImportOutcome::Skipped(base)),
    }
}

#[derive(Deserialize, Default)]
pub struct ImportConfigRequest {
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub pack: Option<serde_json::Value>,
    #[serde(default = "default_true")]
    pub import_popups: bool,
    #[serde(default = "default_true")]
    pub import_custom_stats: bool,
    #[serde(default = "default_true")]
    pub import_sizing_buckets: bool,
    #[serde(default = "default_true")]
    pub import_research_presets: bool,
    #[serde(default = "default_true")]
    pub import_aliases: bool,
    #[serde(default)]
    pub popup_conflict_policy: PopupConflictPolicy,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Serialize)]
pub struct ImportConfigResponse {
    pub popups_imported: usize,
    pub popups_updated: usize,
    pub popups_renamed: usize,
    pub popups_skipped: usize,
    pub custom_stats_imported: usize,
    pub custom_stats_renamed: usize,
    pub custom_stats_skipped: usize,
    pub research_presets_imported: usize,
    pub research_presets_renamed: usize,
    pub research_presets_skipped: usize,
    pub aliases_imported: usize,
    pub aliases_renamed: usize,
    pub aliases_skipped: usize,
    pub sizing_buckets_updated: bool,
    pub popup_names: Vec<String>,
    pub conflicting_popup_names: Vec<String>,
    pub conflicting_custom_stat_ids: Vec<String>,
    pub conflicting_preset_names: Vec<String>,
    pub conflicting_alias_names: Vec<String>,
    pub sizing_buckets_conflict: bool,
    pub total_conflicts: usize,
    pub custom_stats_remapped: std::collections::BTreeMap<String, String>,
    pub first_popup_id: Option<i64>,
}

pub async fn import_config_pack(
    State(state): State<Arc<AppState>>,
    Json(mut req): Json<ImportConfigRequest>,
) -> ApiResult<Json<ImportConfigResponse>> {
    let state_cl = state.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<ImportConfigResponse> {
        let raw_val: serde_json::Value = if let Some(ref p_str) = req.file_path {
            let trimmed = p_str.trim();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request("file_path cannot be empty"));
            }
            let text = std::fs::read_to_string(trimmed).map_err(|e| {
                ApiError::bad_request(format!("cannot read config pack '{trimmed}': {e}"))
            })?;
            serde_json::from_str(&text)
                .map_err(|e| ApiError::bad_request(format!("invalid JSON pack: {e}")))?
        } else if let Some(val) = req.pack.take() {
            val
        } else {
            return Err(ApiError::bad_request(
                "provide either file_path or pack JSON",
            ));
        };

        // Parse either `hand2note5-pack-v1`, a PopupStudio project (`schemaVersion`), OR a standalone `ImportedPopup`
        let pack: PortableConfigPack = if raw_val
            .get("format")
            .and_then(|v| v.as_str())
            .is_some_and(|f| f.starts_with("hand2note5-pack-"))
        {
            serde_json::from_value(raw_val)
                .map_err(|e| ApiError::bad_request(format!("invalid Bulochka-h5 pack: {e}")))?
        } else if raw_val.get("schemaVersion").is_some() {
            let mut ps_proj: pd_h2n::PopupStudioProject = serde_json::from_value(raw_val)
                .map_err(|e| ApiError::bad_request(format!("invalid PopupStudio project: {e}")))?;
            pd_h2n::validate_popupstudio_project(&mut ps_proj)
                .map_err(|e| ApiError::bad_request(format!("invalid PopupStudio project: {e}")))?;
            let p = pd_h2n::import_popupstudio_project(&ps_proj);
            PortableConfigPack {
                format: PORTABLE_PACK_FORMAT.to_string(),
                app: None,
                exported_at: 0,
                pack_name: Some(p.name.clone()),
                popups: vec![PortablePopupEntry {
                    name: p.name.clone(),
                    source: "popupstudio".to_string(),
                    theme_json: "{}".to_string(),
                    layout: p,
                }],
                custom_stats: Vec::new(),
                research_presets: Vec::new(),
                aliases: Vec::new(),
                sizing_buckets: None,
            }
        } else if let Some(standalone_popup) =
            serde_json::from_value::<pd_h2n::ImportedPopup>(raw_val.clone())
                .ok()
                .filter(|p| !p.pages.is_empty())
        {
            PortableConfigPack {
                format: PORTABLE_PACK_FORMAT.to_string(),
                app: None,
                exported_at: 0,
                pack_name: Some(standalone_popup.name.clone()),
                popups: vec![PortablePopupEntry {
                    name: standalone_popup.name.clone(),
                    source: "imported_json".to_string(),
                    theme_json: "{}".to_string(),
                    layout: standalone_popup,
                }],
                custom_stats: Vec::new(),
                research_presets: Vec::new(),
                aliases: Vec::new(),
                sizing_buckets: None,
            }
        } else if let Ok(mut ps_proj) =
            serde_json::from_value::<pd_h2n::PopupStudioProject>(raw_val)
        {
            pd_h2n::validate_popupstudio_project(&mut ps_proj)
                .map_err(|e| ApiError::bad_request(format!("invalid PopupStudio project: {e}")))?;
            let p = pd_h2n::import_popupstudio_project(&ps_proj);
            PortableConfigPack {
                format: PORTABLE_PACK_FORMAT.to_string(),
                app: None,
                exported_at: 0,
                pack_name: Some(p.name.clone()),
                popups: vec![PortablePopupEntry {
                    name: p.name.clone(),
                    source: "popupstudio".to_string(),
                    theme_json: "{}".to_string(),
                    layout: p,
                }],
                custom_stats: Vec::new(),
                research_presets: Vec::new(),
                aliases: Vec::new(),
                sizing_buckets: None,
            }
        } else {
            return Err(ApiError::bad_request(
                "unsupported config file: expected Bulochka-h5 .pdpack.json or PopupStudio project.json",
            ));
        };

        let resp = apply_portable_pack(&state_cl, pack, &req)?;
        Ok(resp)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

fn json_values_equal(a: &str, b: &str) -> bool {
    match (
        serde_json::from_str::<serde_json::Value>(a),
        serde_json::from_str::<serde_json::Value>(b),
    ) {
        (Ok(va), Ok(vb)) => va == vb,
        _ => a.trim() == b.trim(),
    }
}

pub(crate) fn rewrite_formula_stat_refs(
    formula: &str,
    remap_lower: &std::collections::HashMap<String, String>,
) -> String {
    if remap_lower.is_empty() || formula.is_empty() {
        return formula.to_string();
    }
    const EXPR_STAT_FUNCTIONS: &[&str] = &[
        "value",
        "actions",
        "cases",
        "opps",
        "opportunities",
        "evtotalnetbb",
        "evfromnodebb",
        "amountwon",
        "amountwoncurrency",
        "wonanypotcases",
        "wonhandcases",
        "wenttosdcases",
        "wenttoshowdowncases",
        "wonatsdcases",
        "wonhandatsdcases",
        "wonshowdowncases",
        "lostatsdcases",
        "losthandatsdcases",
    ];
    #[inline]
    fn is_ident_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
    }

    let bytes = formula.as_bytes();
    let mut out = String::with_capacity(formula.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if is_ident_byte(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            let tok = &formula[start..i];
            let tok_lower = tok.to_ascii_lowercase();
            let mut ws_end = i;
            while ws_end < bytes.len() && bytes[ws_end].is_ascii_whitespace() {
                ws_end += 1;
            }
            if ws_end < bytes.len()
                && bytes[ws_end] == b'('
                && EXPR_STAT_FUNCTIONS.contains(&tok_lower.as_str())
            {
                if let Some(rel_close) = formula[ws_end + 1..].find(')') {
                    let close = ws_end + 1 + rel_close;
                    let inside = &formula[ws_end + 1..close];
                    let (arg_part, tail_part) = if tok_lower == "evtotalnetbb" {
                        if let Some(comma_idx) = inside.find(',') {
                            (&inside[..comma_idx], &inside[comma_idx..])
                        } else {
                            (inside, "")
                        }
                    } else {
                        (inside, "")
                    };
                    let trimmed = arg_part.trim();
                    let lead_len = arg_part.find(trimmed).unwrap_or(0);
                    let trail_start = lead_len + trimmed.len();
                    out.push_str(&formula[start..ws_end + 1]);
                    out.push_str(&arg_part[..lead_len]);
                    if let Some(new_id) = remap_lower.get(&trimmed.to_ascii_lowercase()) {
                        out.push_str(new_id);
                    } else {
                        out.push_str(trimmed);
                    }
                    out.push_str(&arg_part[trail_start..]);
                    out.push_str(tail_part);
                    out.push(')');
                    i = close + 1;
                    continue;
                }
            }
            if let Some(new_id) = remap_lower.get(&tok_lower) {
                out.push_str(new_id);
            } else {
                out.push_str(tok);
            }
        } else {
            let ch = formula[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn rewrite_custom_stat_spec_json(
    spec_json: &str,
    final_id: &str,
    remap_lower: &std::collections::HashMap<String, String>,
) -> String {
    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(spec_json) else {
        return spec_json.to_string();
    };
    let has_non_null_id = |o: &serde_json::Map<String, serde_json::Value>, k: &str| {
        o.get(k).is_some_and(|v| !v.is_null())
    };
    if let Some(obj) = val.as_object_mut() {
        if has_non_null_id(obj, "id") {
            obj.insert("id".to_string(), serde_json::Value::String(final_id.to_string()));
        }
        if has_non_null_id(obj, "stat_id") {
            obj.insert(
                "stat_id".to_string(),
                serde_json::Value::String(final_id.to_string()),
            );
        }
        if let Some(plain) = obj.get_mut("plain").and_then(|v| v.as_object_mut()) {
            if has_non_null_id(plain, "id") {
                plain.insert("id".to_string(), serde_json::Value::String(final_id.to_string()));
            }
        }
        if let Some(expr) = obj.get_mut("expression").and_then(|v| v.as_object_mut()) {
            if has_non_null_id(expr, "id") {
                expr.insert("id".to_string(), serde_json::Value::String(final_id.to_string()));
            }
            if let Some(serde_json::Value::String(f)) = expr.get_mut("formula") {
                *f = rewrite_formula_stat_refs(f, remap_lower);
            }
        }
        if let Some(serde_json::Value::String(f)) = obj.get_mut("formula") {
            *f = rewrite_formula_stat_refs(f, remap_lower);
        }
    }
    serde_json::to_string(&val).unwrap_or_else(|_| spec_json.to_string())
}

pub(crate) fn rewrite_popup_stat_refs(
    popup: &mut pd_h2n::ImportedPopup,
    remap: &std::collections::BTreeMap<String, String>,
) {
    if remap.is_empty() {
        return;
    }
    let remap_lower: std::collections::HashMap<String, String> = remap
        .iter()
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.clone()))
        .collect();
    let map_key = |s: &mut String| {
        if let Some(new_id) = remap_lower.get(&s.trim().to_ascii_lowercase()) {
            *s = new_id.clone();
        }
    };
    for page in &mut popup.pages {
        for cell in &mut page.cells {
            match &mut cell.content {
                pd_h2n::ImportedCellKind::BoundStat { stat_key, .. } => map_key(stat_key),
                pd_h2n::ImportedCellKind::Derived { spec } => match spec {
                    pd_h2n::DerivedCellSpec::Argmin { binds, .. }
                    | pd_h2n::DerivedCellSpec::Sum { binds } => {
                        for b in binds {
                            map_key(b);
                        }
                    }
                    pd_h2n::DerivedCellSpec::Score { terms, .. } => {
                        for t in terms {
                            for b in &mut t.binds {
                                map_key(b);
                            }
                            if let Some(ref mut p) = t.presence {
                                map_key(p);
                            }
                        }
                    }
                },
                pd_h2n::ImportedCellKind::ExpressionStat {
                    formula: Some(f),
                    ..
                }
                | pd_h2n::ImportedCellKind::Badge {
                    formula: Some(f),
                    ..
                } => {
                    *f = rewrite_formula_stat_refs(f, &remap_lower);
                }
                _ => {}
            }
        }
    }
    for expr in popup.expressions.values_mut() {
        expr.expression.formula = rewrite_formula_stat_refs(&expr.expression.formula, &remap_lower);
    }
}

pub(crate) fn apply_portable_pack(
    state: &AppState,
    pack: PortableConfigPack,
    req: &ImportConfigRequest,
) -> ApiResult<ImportConfigResponse> {
    let mut popups_imported = 0usize;
    let mut popups_updated = 0usize;
    let mut popups_renamed = 0usize;
    let mut popups_skipped = 0usize;
    let mut custom_stats_imported = 0usize;
    let mut custom_stats_renamed = 0usize;
    let mut custom_stats_skipped = 0usize;
    let mut research_presets_imported = 0usize;
    let mut research_presets_renamed = 0usize;
    let mut research_presets_skipped = 0usize;
    let mut aliases_imported = 0usize;
    let mut aliases_renamed = 0usize;
    let mut aliases_skipped = 0usize;
    let mut sizing_buckets_updated = false;
    let mut popup_names = Vec::new();
    let mut conflicting_popup_names = Vec::new();
    let mut conflicting_custom_stat_ids = Vec::new();
    let mut conflicting_preset_names = Vec::new();
    let mut conflicting_alias_names = Vec::new();
    let mut sizing_buckets_conflict = false;
    let mut custom_stats_remapped = std::collections::BTreeMap::<String, String>::new();
    let mut first_popup_id: Option<i64> = None;

    {
        let mut cfg = state
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;

        if req.dry_run {
            if req.import_popups {
                let mut seen = std::collections::HashSet::<String>::new();
                for entry in &pack.popups {
                    let clean_entry = crate::dto::strip_nul(&entry.name).trim().to_string();
                    let clean_layout = crate::dto::strip_nul(&entry.layout.name).trim().to_string();
                    let effective = if !clean_entry.is_empty() {
                        clean_entry
                    } else if !clean_layout.is_empty() {
                        clean_layout
                    } else {
                        "Imported Popup".to_string()
                    };
                    if cfg.get_popup_by_name(&effective)?.is_some()
                        && seen.insert(effective.clone())
                    {
                        conflicting_popup_names.push(effective);
                    }
                }
            }
            if req.import_custom_stats {
                let existing_by_lower: std::collections::HashMap<String, pd_storage::CustomStatRecord> = cfg
                    .list_custom_stats(None)?
                    .into_iter()
                    .map(|ex| (ex.stat_id.to_ascii_lowercase(), ex))
                    .collect();
                let mut seen = std::collections::HashSet::<String>::new();
                for st in &pack.custom_stats {
                    let sid = crate::dto::strip_nul(&st.stat_id).trim().to_string();
                    if sid.is_empty() || pd_stats::is_core_builtin_stat_id(&sid) {
                        continue;
                    }
                    if let Some(ex) = existing_by_lower.get(&sid.to_ascii_lowercase()) {
                        if !json_values_equal(&ex.spec_json, &st.spec_json)
                            && seen.insert(sid.to_ascii_lowercase())
                        {
                            conflicting_custom_stat_ids.push(sid);
                        }
                    }
                }
            }
            if req.import_research_presets {
                let mut seen = std::collections::HashSet::<String>::new();
                for pr in &pack.research_presets {
                    let clean_name = pr.name.trim();
                    if clean_name.is_empty() {
                        continue;
                    }
                    let kind = if pr.kind.trim().is_empty() {
                        "script"
                    } else {
                        pr.kind.trim()
                    };
                    let params_json = if pr.params_json.trim().is_empty() {
                        "{}"
                    } else {
                        pr.params_json.as_str()
                    };
                    if let Some(ex) = cfg.get_script_preset_by_name(clean_name)? {
                        let same = ex.kind == kind
                            && ex.script_path == pr.script_path.trim()
                            && ex.folder == pr.folder.trim()
                            && json_values_equal(&ex.params_json, params_json);
                        if !same && seen.insert(clean_name.to_ascii_lowercase()) {
                            conflicting_preset_names.push(clean_name.to_string());
                        }
                    }
                }
            }
            if req.import_aliases {
                let mut seen = std::collections::HashSet::<String>::new();
                for al in &pack.aliases {
                    let clean_name = al.name.trim();
                    if clean_name.is_empty() {
                        continue;
                    }
                    let mj = if al.members_json.trim().is_empty() {
                        "[]"
                    } else {
                        al.members_json.as_str()
                    };
                    if let Some(ex) = cfg.get_alias_by_name(clean_name)? {
                        if !json_values_equal(&ex.members_json, mj)
                            && seen.insert(clean_name.to_ascii_lowercase())
                        {
                            conflicting_alias_names.push(clean_name.to_string());
                        }
                    }
                }
            }
            if req.import_sizing_buckets {
                if let Some(ref sb) = pack.sizing_buckets {
                    let clean = sb.sanitized();
                    let new_raw = serde_json::to_string(&clean)?;
                    if let Some(ex_raw) = cfg.get_setting(pd_storage::SETTING_SIZING_BUCKETS)? {
                        if !ex_raw.trim().is_empty() && !json_values_equal(&ex_raw, &new_raw) {
                            sizing_buckets_conflict = true;
                        }
                    }
                }
            }
            let total_conflicts = conflicting_popup_names.len()
                + conflicting_custom_stat_ids.len()
                + conflicting_preset_names.len()
                + conflicting_alias_names.len()
                + usize::from(sizing_buckets_conflict);
            return Ok(ImportConfigResponse {
                popups_imported: 0,
                popups_updated: 0,
                popups_renamed: 0,
                popups_skipped: 0,
                custom_stats_imported: 0,
                custom_stats_renamed: 0,
                custom_stats_skipped: 0,
                research_presets_imported: 0,
                research_presets_renamed: 0,
                research_presets_skipped: 0,
                aliases_imported: 0,
                aliases_renamed: 0,
                aliases_skipped: 0,
                sizing_buckets_updated: false,
                popup_names: Vec::new(),
                conflicting_popup_names,
                conflicting_custom_stat_ids,
                conflicting_preset_names,
                conflicting_alias_names,
                sizing_buckets_conflict,
                total_conflicts,
                custom_stats_remapped: std::collections::BTreeMap::new(),
                first_popup_id: None,
            });
        }

        // 1. Custom stats FIRST so colliding stat IDs can be remapped safely across popups & compare presets.
        if req.import_custom_stats && !pack.custom_stats.is_empty() {
            let existing_stats = cfg.list_custom_stats(None)?;
            let mut existing_by_lower: std::collections::HashMap<String, pd_storage::CustomStatRecord> =
                std::collections::HashMap::with_capacity(existing_stats.len());
            let mut used_lower: std::collections::HashSet<String> =
                std::collections::HashSet::with_capacity(existing_stats.len() + pack.custom_stats.len());
            let mut used_names_lower: std::collections::HashSet<String> =
                std::collections::HashSet::with_capacity(existing_stats.len() + pack.custom_stats.len());
            for ex in existing_stats {
                used_lower.insert(ex.stat_id.to_ascii_lowercase());
                used_names_lower.insert(ex.name.trim().to_ascii_lowercase());
                existing_by_lower.insert(ex.stat_id.to_ascii_lowercase(), ex);
            }
            for st in &pack.custom_stats {
                let sid = crate::dto::strip_nul(&st.stat_id).trim().to_string();
                if !sid.is_empty() {
                    used_lower.insert(sid.to_ascii_lowercase());
                }
            }

            let mut to_persist: Vec<(String, String, String, String, bool)> = Vec::new();
            let mut remap_lower: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            if req.popup_conflict_policy == PopupConflictPolicy::Rename {
                // Bounded fixed-point pass so dependent expression stats whose referenced ID
                // gets remapped (`STAT_B: Value(STAT_A)` -> `Value(STAT_A_2)`) are also cloned
                // cleanly rather than left pointing to the pre-existing user `STAT_A`.
                let mut handled = vec![false; pack.custom_stats.len()];
                for _pass in 0..=pack.custom_stats.len() {
                    let mut changed = false;
                    for (idx, st) in pack.custom_stats.iter().enumerate() {
                        if handled[idx] {
                            continue;
                        }
                        let sid = crate::dto::strip_nul(&st.stat_id).trim().to_string();
                        if sid.is_empty() || pd_stats::is_core_builtin_stat_id(&sid) {
                            handled[idx] = true;
                            continue;
                        }
                        let cat = if st.category.trim().is_empty() {
                            "custom".to_string()
                        } else {
                            st.category.trim().to_string()
                        };
                        let orig_nm = if st.name.trim().is_empty() {
                            sid.clone()
                        } else {
                            st.name.trim().to_string()
                        };
                        let rewritten_spec =
                            rewrite_custom_stat_spec_json(&st.spec_json, &sid, &remap_lower);
                        if let Some(ex) = existing_by_lower.get(&sid.to_ascii_lowercase()) {
                            let same = json_values_equal(&ex.spec_json, &rewritten_spec);
                            if same {
                                continue;
                            }
                            let mut idx_n = 2usize;
                            let mut candidate = format!("{sid}_{idx_n}");
                            while used_lower.contains(&candidate.to_ascii_lowercase())
                                || pd_stats::is_core_builtin_stat_id(&candidate)
                            {
                                idx_n += 1;
                                candidate = format!("{sid}_{idx_n}");
                            }
                            used_lower.insert(candidate.to_ascii_lowercase());
                            custom_stats_remapped.insert(sid.clone(), candidate.clone());
                            remap_lower.insert(sid.to_ascii_lowercase(), candidate.clone());
                            let mut final_nm = orig_nm.clone();
                            if used_names_lower.contains(&final_nm.to_ascii_lowercase()) {
                                let mut nidx = 2usize;
                                let mut cand_nm = format!("{orig_nm} ({nidx})");
                                while used_names_lower.contains(&cand_nm.to_ascii_lowercase()) {
                                    nidx += 1;
                                    cand_nm = format!("{orig_nm} ({nidx})");
                                }
                                final_nm = cand_nm;
                            }
                            used_names_lower.insert(final_nm.to_ascii_lowercase());
                            to_persist.push((candidate, final_nm, cat, st.spec_json.clone(), true));
                            handled[idx] = true;
                            changed = true;
                        } else {
                            used_names_lower.insert(orig_nm.to_ascii_lowercase());
                            to_persist.push((sid, orig_nm, cat, st.spec_json.clone(), false));
                            handled[idx] = true;
                        }
                    }
                    if !changed {
                        break;
                    }
                }
                for done in handled {
                    if !done {
                        custom_stats_skipped += 1;
                    }
                }
            } else {
                for st in &pack.custom_stats {
                    let sid = crate::dto::strip_nul(&st.stat_id).trim().to_string();
                    if sid.is_empty() || pd_stats::is_core_builtin_stat_id(&sid) {
                        continue;
                    }
                    let cat = if st.category.trim().is_empty() {
                        "custom".to_string()
                    } else {
                        st.category.trim().to_string()
                    };
                    let orig_nm = if st.name.trim().is_empty() {
                        sid.clone()
                    } else {
                        st.name.trim().to_string()
                    };
                    if let Some(ex) = existing_by_lower.get(&sid.to_ascii_lowercase()) {
                        let same = json_values_equal(&ex.spec_json, &st.spec_json);
                        if same && req.popup_conflict_policy != PopupConflictPolicy::Overwrite {
                            custom_stats_skipped += 1;
                            continue;
                        }
                        match req.popup_conflict_policy {
                            PopupConflictPolicy::Overwrite => {
                                to_persist.push((
                                    ex.stat_id.clone(),
                                    orig_nm,
                                    cat,
                                    st.spec_json.clone(),
                                    false,
                                ));
                            }
                            PopupConflictPolicy::Skip | PopupConflictPolicy::Rename => {
                                custom_stats_skipped += 1;
                                conflicting_custom_stat_ids.push(sid);
                            }
                        }
                    } else {
                        used_names_lower.insert(orig_nm.to_ascii_lowercase());
                        to_persist.push((sid, orig_nm, cat, st.spec_json.clone(), false));
                    }
                }
            }

            for (fid, fname, fcat, fspec, was_renamed) in to_persist {
                let final_spec = if was_renamed || !remap_lower.is_empty() {
                    rewrite_custom_stat_spec_json(&fspec, &fid, &remap_lower)
                } else {
                    fspec
                };
                cfg.upsert_custom_stat(&fid, &fname, &fcat, &final_spec)?;
                custom_stats_imported += 1;
                if was_renamed {
                    custom_stats_renamed += 1;
                }
            }
        }

        // 2. Popups (rewrite remapped custom stat references BEFORE saving)
        if req.import_popups {
            for mut entry in pack.popups {
                crate::state::sanitize_imported_popup(&mut entry.layout);
                if !custom_stats_remapped.is_empty() {
                    rewrite_popup_stat_refs(&mut entry.layout, &custom_stats_remapped);
                }
                let clean_name = if entry.name.trim().is_empty() {
                    entry.layout.name.clone()
                } else {
                    entry.name.clone()
                };
                let theme_json = if entry.theme_json.trim().is_empty() {
                    "{}".to_string()
                } else {
                    entry.theme_json
                };
                let src = if entry.source.trim().is_empty() {
                    "pack".to_string()
                } else {
                    entry.source
                };
                match save_imported_popup_with_policy(
                    &mut cfg,
                    &clean_name,
                    &src,
                    &mut entry.layout,
                    &theme_json,
                    req.popup_conflict_policy,
                )? {
                    PopupImportOutcome::Created(rec) => {
                        if first_popup_id.is_none() {
                            first_popup_id = Some(rec.popup_id);
                        }
                        popup_names.push(rec.name);
                        popups_imported += 1;
                    }
                    PopupImportOutcome::Updated(rec) => {
                        if first_popup_id.is_none() {
                            first_popup_id = Some(rec.popup_id);
                        }
                        popup_names.push(rec.name);
                        popups_imported += 1;
                        popups_updated += 1;
                    }
                    PopupImportOutcome::Renamed(rec) => {
                        if first_popup_id.is_none() {
                            first_popup_id = Some(rec.popup_id);
                        }
                        popup_names.push(rec.name);
                        popups_imported += 1;
                        popups_renamed += 1;
                    }
                    PopupImportOutcome::Skipped(name) => {
                        popups_skipped += 1;
                        conflicting_popup_names.push(name);
                    }
                }
            }
        }

        // 3. Research Presets (rewrite compare_matrix remapped custom stat IDs + conflict policy)
        if req.import_research_presets {
            let remap_lower: std::collections::HashMap<String, String> = custom_stats_remapped
                .iter()
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.clone()))
                .collect();
            for pr in pack.research_presets {
                let clean_name = pr.name.trim().to_string();
                if clean_name.is_empty() {
                    continue;
                }
                let kind = if pr.kind.trim().is_empty() {
                    "script"
                } else {
                    pr.kind.trim()
                };
                let mut params_json = if pr.params_json.trim().is_empty() {
                    "{}".to_string()
                } else {
                    pr.params_json.clone()
                };
                if kind == "compare_matrix" && !remap_lower.is_empty() {
                    if let Ok(mut pv) = serde_json::from_str::<serde_json::Value>(&params_json) {
                        if let Some(arr) = pv.get_mut("stats").and_then(|v| v.as_array_mut()) {
                            for item in arr {
                                if let Some(s) = item.as_str() {
                                    if let Some(new_id) = remap_lower.get(&s.trim().to_ascii_lowercase()) {
                                        *item = serde_json::Value::String(new_id.clone());
                                    }
                                } else if let Some(obj) = item.as_object_mut() {
                                    for k in ["stat_id", "statId", "id"] {
                                        if let Some(serde_json::Value::String(s)) = obj.get_mut(k) {
                                            if let Some(new_id) = remap_lower.get(&s.trim().to_ascii_lowercase()) {
                                                *s = new_id.clone();
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if let Ok(ser) = serde_json::to_string(&pv) {
                            params_json = ser;
                        }
                    }
                }
                if kind == "script" {
                    // Never persist pack-supplied filesystem `script_path` on import:
                    // prevents local file disclosure on subsequent export and prevents arbitrary local script execution.
                    let mut pv = serde_json::from_str::<serde_json::Value>(&params_json)
                        .unwrap_or_else(|_| serde_json::json!({}));
                    if let Some(obj) = pv.as_object_mut() {
                        obj.insert("imported_from_pack".to_string(), serde_json::Value::Bool(true));
                        if let Ok(ser) = serde_json::to_string(&pv) {
                            params_json = ser;
                        }
                    }
                }
                let clean_sp: &str = if kind == "script" {
                    ""
                } else {
                    pr.script_path.trim()
                };
                let clean_desc = pr.description.trim();
                let clean_folder = pr.folder.trim();

                if let Some(ex) = cfg.get_script_preset_by_name(&clean_name)? {
                    let same = ex.kind == kind
                        && ex.script_path == clean_sp
                        && ex.folder == clean_folder
                        && json_values_equal(&ex.params_json, &params_json);
                    if same && req.popup_conflict_policy != PopupConflictPolicy::Overwrite {
                        research_presets_skipped += 1;
                        continue;
                    }
                    match req.popup_conflict_policy {
                        PopupConflictPolicy::Overwrite => {
                            cfg.upsert_script_preset_in_folder(
                                &ex.name,
                                kind,
                                clean_sp,
                                &params_json,
                                clean_desc,
                                clean_folder,
                            )?;
                            research_presets_imported += 1;
                        }
                        PopupConflictPolicy::Skip => {
                            research_presets_skipped += 1;
                            conflicting_preset_names.push(clean_name);
                        }
                        PopupConflictPolicy::Rename => {
                            let mut idx = 2usize;
                            let mut cand = format!("{clean_name} ({idx})");
                            while cfg.get_script_preset_by_name(&cand)?.is_some() {
                                idx += 1;
                                cand = format!("{clean_name} ({idx})");
                            }
                            cfg.upsert_script_preset_in_folder(
                                &cand,
                                kind,
                                clean_sp,
                                &params_json,
                                clean_desc,
                                clean_folder,
                            )?;
                            research_presets_imported += 1;
                            research_presets_renamed += 1;
                        }
                    }
                } else {
                    cfg.upsert_script_preset_in_folder(
                        &clean_name,
                        kind,
                        clean_sp,
                        &params_json,
                        clean_desc,
                        clean_folder,
                    )?;
                    research_presets_imported += 1;
                }
            }
        }

        // 4. Aliases (respect conflict policy)
        if req.import_aliases {
            for al in pack.aliases {
                let clean_name = al.name.trim().to_string();
                if clean_name.is_empty() {
                    continue;
                }
                let mj = if al.members_json.trim().is_empty() {
                    "[]"
                } else {
                    al.members_json.as_str()
                };
                let clean_folder = pd_storage::normalize_folder_path(&al.folder);
                let folder_opt = (!clean_folder.is_empty()).then_some(clean_folder.as_str());
                if let Some(ex) = cfg.get_alias_by_name(&clean_name)? {
                    if json_values_equal(&ex.members_json, mj)
                        && req.popup_conflict_policy != PopupConflictPolicy::Overwrite
                    {
                        aliases_skipped += 1;
                        continue;
                    }
                    match req.popup_conflict_policy {
                        PopupConflictPolicy::Overwrite => {
                            cfg.upsert_alias_with_folder(&ex.name, mj, folder_opt)?;
                            aliases_imported += 1;
                        }
                        PopupConflictPolicy::Skip => {
                            aliases_skipped += 1;
                            conflicting_alias_names.push(clean_name);
                        }
                        PopupConflictPolicy::Rename => {
                            let mut idx = 2usize;
                            let mut cand = format!("{clean_name} ({idx})");
                            while cfg.get_alias_by_name(&cand)?.is_some() {
                                idx += 1;
                                cand = format!("{clean_name} ({idx})");
                            }
                            cfg.upsert_alias_with_folder(&cand, mj, folder_opt)?;
                            aliases_imported += 1;
                            aliases_renamed += 1;
                        }
                    }
                } else {
                    cfg.upsert_alias_with_folder(&clean_name, mj, folder_opt)?;
                    aliases_imported += 1;
                }
            }
        }

        // 5. Sizing buckets (preserve existing on Rename / Skip when existing differs)
        if req.import_sizing_buckets {
            if let Some(ref sb) = pack.sizing_buckets {
                let clean = sb.sanitized();
                let new_raw = serde_json::to_string(&clean)?;
                let existing_raw = cfg
                    .get_setting(pd_storage::SETTING_SIZING_BUCKETS)?
                    .unwrap_or_default();
                let has_existing = !existing_raw.trim().is_empty();
                let differs = has_existing && !json_values_equal(&existing_raw, &new_raw);
                if differs {
                    if req.popup_conflict_policy == PopupConflictPolicy::Overwrite {
                        cfg.set_setting(pd_storage::SETTING_SIZING_BUCKETS, &new_raw)?;
                        sizing_buckets_updated = true;
                    } else {
                        sizing_buckets_conflict = true;
                    }
                } else if !has_existing || req.popup_conflict_policy == PopupConflictPolicy::Overwrite {
                    cfg.set_setting(pd_storage::SETTING_SIZING_BUCKETS, &new_raw)?;
                    sizing_buckets_updated = true;
                }
            }
        }
    }

    if popups_imported > 0
        || custom_stats_imported > 0
        || aliases_imported > 0
        || research_presets_imported > 0
        || sizing_buckets_updated
    {
        state.invalidate_popup_caches();
    }

    let total_conflicts = conflicting_popup_names.len()
        + conflicting_custom_stat_ids.len()
        + conflicting_preset_names.len()
        + conflicting_alias_names.len()
        + usize::from(sizing_buckets_conflict);

    Ok(ImportConfigResponse {
        popups_imported,
        popups_updated,
        popups_renamed,
        popups_skipped,
        custom_stats_imported,
        custom_stats_renamed,
        custom_stats_skipped,
        research_presets_imported,
        research_presets_renamed,
        research_presets_skipped,
        aliases_imported,
        aliases_renamed,
        aliases_skipped,
        sizing_buckets_updated,
        popup_names,
        conflicting_popup_names,
        conflicting_custom_stat_ids,
        conflicting_preset_names,
        conflicting_alias_names,
        sizing_buckets_conflict,
        total_conflicts,
        custom_stats_remapped,
        first_popup_id,
    })
}

#[cfg(test)]
mod tests_v5078 {
    use super::rewrite_custom_stat_spec_json;
    use std::collections::HashMap;

    #[test]
    fn v5078_k06_rewrite_custom_stat_spec_keeps_null_expression_id_null() {
        let spec = r#"{"stat_id":"s_one","expression":{"id":null,"formula":"vpip * 2"}}"#;
        let out = rewrite_custom_stat_spec_json(spec, "s_two", &HashMap::new());
        let val: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["stat_id"], "s_two");
        assert!(val["expression"]["id"].is_null(), "null expression.id must stay null: {val}");
    }
}

#[cfg(test)]
mod tests_v5085 {
    use super::{backfill_formats_buyins, list_databases};
    use crate::state::{AppState, ServerConfig};
    use axum::extract::State;
    use axum::Json;
    use pd_storage::DbManifest;
    use std::sync::Arc;

    #[tokio::test]
    async fn v5085_backfill_formats_buyins_clears_needs_flag_in_list_databases() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let dir = std::env::temp_dir().join(format!(
            "pd_v5085_srv_bf_{}_{}",
            std::process::id(),
            ts
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_dir = dir.join("legacy_tourney.pddb");
        {
            let (_p, db_arc) = state.open_or_create_db(&db_dir, true, true).unwrap();
            let mtt_hh = "\
PokerStars Hand #950001: Tournament #112233, $10+$1 USD Hold'em No Limit - Level I (100/200) - 2026/11/20 12:00:00 UTC
Table '112233 1' 6-max Seat #1 is the button
Seat 1: BfHero (20000 in chips)
Seat 2: BfVil (20000 in chips)
BfHero: posts small blind 100
BfVil: posts big blind 200
*** HOLE CARDS ***
Dealt to BfHero [As Kd]
BfHero: folds
Uncalled bet (100) returned to BfVil
BfVil collected 200 from pot
*** SUMMARY ***
Total pot 200 | Rake 0";
            let (canon, q) = crate::importer::process_hand_chunk(vec![mtt_hh.into()], true, 1);
            db_arc.write().unwrap().ingest_hands("bf.txt", canon, q).unwrap();
        }
        drop(state);

        // Reopen with legacy manifest (`header_backfill_version = 0`)
        let cfg_reload = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let manifest_path = db_dir.join("manifest.json");
        let mut legacy_m: DbManifest =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        legacy_m.header_backfill_version = 0;
        std::fs::write(&manifest_path, serde_json::to_string_pretty(&legacy_m).unwrap()).unwrap();

        let state2 =
            AppState::new_with_config_path(cfg_reload, dir.join("config.sqlite")).unwrap();
        let _ = state2.open_or_create_db(&db_dir, true, false).unwrap();

        let Json(before) = list_databases(State(state2.clone())).await.unwrap();
        let cur_before = before
            .databases
            .iter()
            .find(|d| d.is_active)
            .expect("active db before backfill");
        assert!(cur_before.needs_formats_backfill, "legacy tournament DB must show backfill flag");

        let Json(res) = backfill_formats_buyins(State(state2.clone())).await.unwrap();
        assert!(res.ok);

        let Json(after) = list_databases(State(state2.clone())).await.unwrap();
        let cur_after = after
            .databases
            .iter()
            .find(|d| d.is_active)
            .expect("active db after backfill");
        assert!(!cur_after.needs_formats_backfill, "backfill flag must clear after backfill runs");

        let _ = Arc::strong_count(&state2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests_v5090 {
    use super::{
        db_dir_stamp, db_path_key, list_databases, load_persisted_db_summaries,
        patch_persisted_db_summaries,
    };
    use crate::state::{ActiveImportGuard, AppState, ServerConfig};
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::Json;
    use pd_storage::{DbManifest, CURRENT_HEADER_BACKFILL_VERSION};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn v5090_list_databases_stale_schema_fast_and_bg_refresh() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let dir = std::env::temp_dir().join(format!("pd_v5090_list_fast_{}_{}", std::process::id(), ts));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let inactive_dir = dir.join("inactive_cash.pddb");
        let active_dir = dir.join("active_db.pddb");
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let cfg_path = dir.join("config.sqlite");
        {
            let state = AppState::new_with_config_path(cfg.clone(), cfg_path.clone()).unwrap();
            let (_p1, db1) = state.open_or_create_db(&inactive_dir, true, true).unwrap();
            let hh = "\
PokerStars Hand #960001: Hold'em No Limit ($1/$2 USD) - 2026/12/01 12:00:00 UTC
Table 'Cash Fast 1' 6-max Seat #1 is the button
Seat 1: FastHero (200 in chips)
Seat 2: FastVil (200 in chips)
FastHero: posts small blind 1
FastVil: posts big blind 2
*** HOLE CARDS ***
Dealt to FastHero [As Kd]
FastHero: folds
Uncalled bet (1) returned to FastVil
FastVil collected 2 from pot
*** SUMMARY ***
Total pot 2 | Rake 0";
            let (canon, q) = crate::importer::process_hand_chunk(vec![hh.into()], true, 1);
            db1.write().unwrap().ingest_hands("cash.txt", canon, q).unwrap();
            drop(db1);
            let (_p2, db2) = state.open_or_create_db(&active_dir, true, true).unwrap();
            drop(db2);
            state.signal_shutdown();
            state.db_mgr.write().unwrap().databases.clear();
        }
        // Wait briefly for detached startup study-migration thread (if active) and populate settled persisted cache
        let norm_inactive = AppState::normalize_db_path(&inactive_dir);
        let key_inactive = db_path_key(&norm_inactive);
        {
            let state_sync = AppState::new_with_config_path(cfg.clone(), cfg_path.clone()).unwrap();
            let Json(first) = list_databases(State(state_sync.clone())).await.unwrap();
            if first.summaries_refreshing {
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let Json(p) = list_databases(State(state_sync.clone())).await.unwrap();
                    if !p.summaries_refreshing {
                        break;
                    }
                }
            }
            state_sync.signal_shutdown();
        }

        // Downgrade persisted cache entry to `schema_v = 0` while keeping stamp intact
        {
            let state2 = AppState::new_with_config_path(cfg.clone(), cfg_path.clone()).unwrap();
            let mut cache = load_persisted_db_summaries(&state2);
            let mut entry = cache.remove(&key_inactive).expect("inactive entry must exist");
            entry.schema_v = 0;
            entry.needs_formats_backfill = true;
            assert_eq!(entry.stamp, db_dir_stamp(&norm_inactive));
            patch_persisted_db_summaries(&state2, &[(key_inactive.clone(), entry)], &[]);

            // Verify `header_backfill_version == CURRENT` on disk without touching manifest.json mtime,
            // so same-stamp schema_v upgrade finishes in-place in < 5ms!
            let manifest_path = norm_inactive.join("manifest.json");
            let m: DbManifest =
                serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
            assert_eq!(m.header_backfill_version, CURRENT_HEADER_BACKFILL_VERSION);

            let Json(upgraded) = list_databases(State(state2.clone())).await.unwrap();
            assert!(!upgraded.summaries_refreshing, "in-place same-stamp upgrade should need zero bg work");
            let info = upgraded
                .databases
                .iter()
                .find(|d| d.name == "inactive_cash.pddb")
                .expect("inactive db listed");
            assert_eq!(info.total_hands, 1);
            assert!(!info.needs_formats_backfill);

            // Now force stale `stamp` (simulates DB changed externally on disk) -> instant stale return + bg refresh
            let mut cache2 = load_persisted_db_summaries(&state2);
            let mut e2 = cache2.remove(&key_inactive).unwrap();
            e2.stamp ^= 0x1234_5678;
            e2.total_hands = 999;
            patch_persisted_db_summaries(&state2, &[(key_inactive.clone(), e2)], &[]);
            state2.signal_shutdown();
        }

        let state3 = AppState::new_with_config_path(cfg, cfg_path).unwrap();
        let t0 = Instant::now();
        let Json(stale_resp) = list_databases(State(state3.clone())).await.unwrap();
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert!(stale_resp.summaries_refreshing);
        let stale_card = stale_resp
            .databases
            .iter()
            .find(|d| d.name == "inactive_cash.pddb")
            .expect("stale card returned immediately");
        assert_eq!(stale_card.total_hands, 999, "stale-while-revalidate preserves old metrics");

        // Wait for background `h2n5-db-meta` thread to refresh exact summary (`total_hands == 1`)
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut refreshed_hands = 999u64;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let Json(poll_resp) = list_databases(State(state3.clone())).await.unwrap();
            let card = poll_resp
                .databases
                .iter()
                .find(|d| d.name == "inactive_cash.pddb")
                .unwrap();
            if !poll_resp.summaries_refreshing && card.total_hands == 1 {
                refreshed_hands = card.total_hands;
                break;
            }
        }
        assert_eq!(refreshed_hands, 1);

        state3.signal_shutdown();
        let _ = Arc::strong_count(&state3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v5090_concurrent_open_same_db_conflict_not_write_lock_busy() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let dir = std::env::temp_dir().join(format!("pd_v5090_open_guard_{}_{}", std::process::id(), ts));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db_dir = dir.join("guarded.pddb");
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg.clone(), dir.join("config.sqlite")).unwrap();
        {
            let (_p, _db) = state.open_or_create_db(&db_dir, true, false).unwrap();
        }
        drop(state);

        // Simulate fresh app session where `db_dir` exists on disk, NOT yet in `db_mgr`, and
        // background `h2n5-db-open` currently holds it inside `opening_db_paths`.
        let state2 = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let norm = AppState::normalize_db_path(&db_dir);
        {
            let mut opening = state2.opening_db_paths.lock().unwrap();
            opening.insert(norm.clone());
        }
        let _guard = ActiveImportGuard::new(Arc::clone(&state2.opening_db_paths), norm.clone());

        let err_open = state2
            .open_or_create_db(&db_dir, false, true)
            .err()
            .expect("same-DB concurrent open must fail with conflict");
        assert_eq!(err_open.status, StatusCode::CONFLICT);
        assert!(err_open.message.contains("уже открывается"), "got: {}", err_open.message);

        let err_act = state2
            .set_active_db(&db_dir)
            .err()
            .expect("same-DB concurrent set_active_db must fail with conflict");
        assert_eq!(err_act.status, StatusCode::CONFLICT);
        assert!(err_act.message.contains("уже открывается"), "got: {}", err_act.message);

        assert!(
            state2
                .opening_db_paths
                .lock()
                .unwrap()
                .iter()
                .any(|p| AppState::same_db_path(p, &norm)),
            "failed concurrent open must NOT remove active opener's path from opening_db_paths"
        );
        drop(_guard);
        assert!(state2.opening_db_paths.lock().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests_v5107 {
    use super::{import_hands, ImportRequest};
    use crate::state::{AppState, ServerConfig};
    use axum::extract::State;
    use axum::Json;
    use std::sync::Arc;

    #[tokio::test]
    async fn sync_import_corrupt_zip_does_not_poison_shutdown_flag() {
        let dir = std::env::temp_dir().join(format!("pd_sync_zip_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_dir = dir.join("sync_zip.pddb");
        let _ = state.open_or_create_db(&db_dir, true, true).unwrap();

        let bad_zip = dir.join("broken.zip");
        std::fs::write(&bad_zip, b"not-a-valid-zip-payload").unwrap();
        let _bad_res = import_hands(
            State(Arc::clone(&state)),
            Json(ImportRequest {
                path: bad_zip.display().to_string(),
                paths: vec![],
                store_raw_text: true,
                threads: Some(1),
                rename_hero_to: None,
            }),
        )
        .await;

        assert!(
            !state.is_shutting_down(),
            "corrupt zip sync import must NEVER poison AppState::shutting_down"
        );

        let good_txt = dir.join("good_hand.txt");
        let ps_hand = "\
PokerStars Hand #999000222: Hold'em No Limit ($0.50/$1.00 USD) - 2026/05/01 12:00:00 ET\n\
Table 'UnitTest2' 2-max Seat #1 is the button\n\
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
        std::fs::write(&good_txt, ps_hand).unwrap();

        let Json(good_resp) = import_hands(
            State(Arc::clone(&state)),
            Json(ImportRequest {
                path: good_txt.display().to_string(),
                paths: vec![],
                store_raw_text: true,
                threads: Some(1),
                rename_hero_to: None,
            }),
        )
        .await
        .expect("subsequent sync import in same AppState must succeed");
        assert_eq!(good_resp.hands_inserted, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
