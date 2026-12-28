//! Streaming filtered hand history export (`.txt` / `.zip` by day or 10k-hand chunks,
//! scoped by Player / Alias / Cohort / Room / All, dates, buy-ins, formats, spot UIDs,
//! and Bulochka Vychitka error zones).

use crate::dto::{
    build_query_filter, resolve_subject_global, strip_nul, strip_windows_unc_prefix_str, FilterSpec,
    SubjectSpec,
};
use crate::error::{ApiError, ApiResult};
#[cfg(feature = "cloud")]
use crate::handlers_bulochka::{
    bulochka_nick_matches_strict, bulochka_nick_matches_strict_excluding,
    cabinet_scope_key_from_state, candidate_dedup_keys_for_remote_hand, collect_other_seat_nicks,
    parse_remote_room,
};
#[cfg(feature = "cloud")]
use crate::handlers_hands::format_raw_hh_with_options;
use crate::handlers_hands::{build_export_hh_with_options, ExportHhOptions};
use crate::state::{AppState, CancelOnDrop, ExportJobHandle, ExportJobStatusDto};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
#[cfg(feature = "cloud")]
use pd_model::{pf_flags, Room};
#[cfg(feature = "cloud")]
use pd_stats::query::QueryFilter;
use pd_stats::query::CompiledFilter;
#[cfg(feature = "cloud")]
use pd_storage::BulochkaCabinetMistakeRecord;
use pd_storage::Database;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Cursor, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

const MAX_BROWSER_DOWNLOAD_HANDS: usize = 50_000;
const MAX_EXPLICIT_UIDS: usize = 200_000;
const RECOMMENDED_ZIP_THRESHOLD: u64 = 50_000;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ExportHandsFilterRequest {
    /// `"db"` (default), `"cabinet"`, `"hand_uids"`, or `"pot_report"`.
    #[serde(default)]
    pub source_mode: Option<String>,
    #[serde(default)]
    pub subject: Option<SubjectSpec>,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub hand_uids: Option<Vec<u64>>,
    #[serde(default)]
    pub pot_report_req: Option<crate::handlers_research::PotsReportRequest>,
    #[serde(default)]
    pub pot_drill: Option<pd_stats::PotBucketDrill>,
    /// `None` / `""` = all DB hands; `"20"` = `<10% + 10-20%`; `"10"` = `<10%`; `"10-20"` = `10-20%`; `"evaluated"` = any evaluated.
    #[serde(default)]
    pub vychitka_zone: Option<String>,
    #[serde(default)]
    pub vychitka_street: Option<String>,
    #[serde(default)]
    pub vychitka_topic: Option<String>,
    #[serde(default)]
    pub vychitka_hero_nick: Option<String>,
    #[serde(default)]
    pub vychitka_only_unreviewed: bool,
    #[serde(default)]
    pub vychitka_only_starred: bool,
    #[serde(default)]
    pub vychitka_player: Option<String>,
    /// `"original"` (default) or `"pokerstars"`.
    #[serde(default)]
    pub format: Option<String>,
    /// `"single_txt"` (default), `"zip_by_day"`, or `"zip_chunks"`.
    #[serde(default)]
    pub output_mode: Option<String>,
    #[serde(default)]
    pub chunk_size: Option<usize>,
    #[serde(default)]
    pub anonymize: bool,
    #[serde(default)]
    pub expected_db_uuid: Option<String>,
    #[serde(default)]
    pub expected_db_snapshot_sig: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ExportHandsStartRequest {
    #[serde(flatten)]
    pub query: ExportHandsFilterRequest,
    pub output_path: String,
}

#[derive(Serialize)]
pub struct ExportHandsPreviewResponse {
    pub matched: u64,
    pub subject_label: String,
    pub source_mode: String,
    pub has_vychitka_evals: bool,
    pub recommended_zip: bool,
    pub browser_download_limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_uuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_snapshot_sig: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CancelExportJobResponse {
    pub job_id: String,
    pub cancelling: bool,
    pub status: ExportJobStatusDto,
}

#[derive(Deserialize)]
pub struct RevealPathRequest {
    pub path: String,
}

#[derive(Serialize)]
pub struct RevealPathResponse {
    pub ok: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportSourceMode {
    Db,
    Cabinet,
    HandUids,
    PotReport,
}

impl ExportSourceMode {
    fn parse(raw: Option<&str>) -> ApiResult<Self> {
        match raw.map(str::trim).unwrap_or("") {
            "" | "db" => Ok(Self::Db),
            "cabinet" => Ok(Self::Cabinet),
            "hand_uids" | "uids" | "spot" => Ok(Self::HandUids),
            "pot_report" | "pots" => Ok(Self::PotReport),
            other => Err(ApiError::bad_request(format!(
                "неизвестный режим экспорта '{other}'"
            ))),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Db => "db",
            Self::Cabinet => "cabinet",
            Self::HandUids => "hand_uids",
            Self::PotReport => "pot_report",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportOutputMode {
    SingleTxt,
    ZipByDay,
    ZipChunks,
}

impl ExportOutputMode {
    fn parse(raw: Option<&str>) -> ApiResult<Self> {
        match raw.map(str::trim).unwrap_or("") {
            "" | "single_txt" | "txt" => Ok(Self::SingleTxt),
            "zip_by_day" | "by_day" => Ok(Self::ZipByDay),
            "zip_chunks" | "chunks" => Ok(Self::ZipChunks),
            other => Err(ApiError::bad_request(format!(
                "неизвестный формат выгрузки '{other}'"
            ))),
        }
    }

    fn is_zip(self) -> bool {
        !matches!(self, Self::SingleTxt)
    }
}

fn parse_export_format(raw: Option<&str>) -> ApiResult<bool> {
    match raw.map(str::trim).unwrap_or("") {
        "" | "original" | "auto" => Ok(false),
        "pokerstars" | "ps" => Ok(true),
        other => Err(ApiError::bad_request(format!(
            "неизвестный формат текста '{other}'"
        ))),
    }
}

#[derive(Clone, Copy)]
struct DbMatchItem {
    hand_uid: u64,
    target_player_id: Option<std::num::NonZeroU64>,
    timestamp_utc: i64,
}

#[cfg(feature = "cloud")]
struct CabinetMatchItem {
    remote_hand_id: String,
    hero_nick: String,
    timestamp_utc: i64,
    raw_text: String,
}

enum ExportPlan {
    Db {
        items: Vec<DbMatchItem>,
        subject_label: String,
        source_mode: ExportSourceMode,
        has_vychitka_evals: bool,
        db_uuid: String,
        db_snapshot_sig: String,
        db_path: PathBuf,
        db_arc: Arc<std::sync::RwLock<Database>>,
    },
    #[cfg(feature = "cloud")]
    Cabinet {
        items: Vec<CabinetMatchItem>,
        subject_label: String,
        has_vychitka_evals: bool,
    },
    CountOnly {
        count: u64,
        subject_label: String,
        source_mode: ExportSourceMode,
        has_vychitka_evals: bool,
        db_uuid: Option<String>,
        db_snapshot_sig: Option<String>,
    },
}

#[derive(Clone, Copy)]
enum ExportPlanLimit {
    Full,
    Capped(usize),
    CountOnly,
}

impl ExportPlan {
    fn len(&self) -> u64 {
        match self {
            Self::Db { items, .. } => items.len() as u64,
            #[cfg(feature = "cloud")]
            Self::Cabinet { items, .. } => items.len() as u64,
            Self::CountOnly { count, .. } => *count,
        }
    }

    fn db_path(&self) -> Option<&PathBuf> {
        match self {
            Self::Db { db_path, .. } => Some(db_path),
            #[cfg(feature = "cloud")]
            Self::Cabinet { .. } => None,
            Self::CountOnly { .. } => None,
        }
    }

    fn preview_dto(&self, browser_limit: usize) -> ExportHandsPreviewResponse {
        let matched = self.len();
        let (subject_label, source_mode, has_vychitka_evals, db_uuid, db_snapshot_sig) = match self {
            Self::Db {
                subject_label,
                source_mode,
                has_vychitka_evals,
                db_uuid,
                db_snapshot_sig,
                ..
            } => (
                subject_label.clone(),
                source_mode.as_str().to_string(),
                *has_vychitka_evals,
                Some(db_uuid.clone()),
                Some(db_snapshot_sig.clone()),
            ),
            Self::CountOnly {
                subject_label,
                source_mode,
                has_vychitka_evals,
                db_uuid,
                db_snapshot_sig,
                ..
            } => (
                subject_label.clone(),
                source_mode.as_str().to_string(),
                *has_vychitka_evals,
                db_uuid.clone(),
                db_snapshot_sig.clone(),
            ),
            #[cfg(feature = "cloud")]
            Self::Cabinet {
                subject_label,
                has_vychitka_evals,
                ..
            } => (
                subject_label.clone(),
                ExportSourceMode::Cabinet.as_str().to_string(),
                *has_vychitka_evals,
                None,
                None,
            ),
        };
        let warning = if matched > browser_limit as u64 {
            Some(format!(
                "Отобрано {} раздач — в десктопном приложении выгрузка пройдёт в потоковом режиме на диск",
                matched
            ))
        } else {
            None
        };
        ExportHandsPreviewResponse {
            matched,
            subject_label,
            source_mode,
            has_vychitka_evals,
            recommended_zip: matched > RECOMMENDED_ZIP_THRESHOLD,
            browser_download_limit: browser_limit,
            db_uuid,
            db_snapshot_sig,
            warning,
        }
    }
}

fn normalize_zone_param(raw: Option<&str>) -> Option<&'static str> {
    let s = raw.map(str::trim).filter(|v| !v.is_empty())?;
    match s.to_ascii_lowercase().as_str() {
        "none" | "off" => None,
        "10" | "<10%" => Some("10"),
        "10-20" | "10-20%" | "10–20%" => Some("10-20"),
        "20" | "<20%" | "mistakes" | "all_mistakes" => Some("20"),
        "all" | "evaluated" | "any" => Some("all"),
        _ => None,
    }
}

#[cfg(feature = "cloud")]
struct VychitkaDbMatcher {
    local_uids_for_pid: HashMap<u64, HashSet<u64>>,
    local_uid_best_pid: HashMap<u64, u64>,
    cab_by_dedup: HashMap<u64, Vec<String>>,
    want_hero_nick: Option<String>,
}

#[cfg(feature = "cloud")]
impl VychitkaDbMatcher {
    fn is_empty_eval_store(&self) -> bool {
        self.local_uid_best_pid.is_empty() && self.cab_by_dedup.is_empty()
    }

    fn matches_player_hand(
        &self,
        db: &Database,
        hand_uid: u64,
        dedup_key: u64,
        pid: u64,
        player_name: Option<&str>,
        is_hero_flag: bool,
    ) -> bool {
        if let Some(uids) = self.local_uids_for_pid.get(&pid) {
            if uids.contains(&hand_uid) {
                return true;
            }
        }
        if dedup_key != 0 {
            if let Some(nicks) = self.cab_by_dedup.get(&dedup_key) {
                let allow_hero = is_hero_flag
                    || player_name.is_some_and(|n| n.trim().eq_ignore_ascii_case("Hero"));
                let target_nick = self.want_hero_nick.as_deref().or(player_name);
                let mut other_nicks_loaded: Option<Vec<String>> = None;
                for row_nick in nicks {
                    let row_trimmed = row_nick.trim();
                    let needs_other_check = allow_hero
                        && !row_trimmed.is_empty()
                        && !target_nick
                            .is_some_and(|tn| row_trimmed.eq_ignore_ascii_case(tn.trim()));
                    let matched = if needs_other_check {
                        let other_nicks = other_nicks_loaded.get_or_insert_with(|| {
                            db.get_hand_summary_by_uid(hand_uid)
                                .ok()
                                .flatten()
                                .map(|(_, players)| {
                                    collect_other_seat_nicks(
                                        &players,
                                        pid,
                                        target_nick,
                                        |p| db.player_name_owned(p).map(|(_, n)| n.to_string()),
                                    )
                                })
                                .unwrap_or_default()
                        });
                        bulochka_nick_matches_strict_excluding(
                            row_nick,
                            target_nick,
                            allow_hero,
                            other_nicks,
                        )
                        .is_some()
                    } else {
                        bulochka_nick_matches_strict(row_nick, target_nick, allow_hero).is_some()
                    };
                    if matched {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn find_matching_seat_for_hand(
        &self,
        db: &Database,
        seg: &pd_storage::SegmentReader,
        hand_uid: u64,
        dedup_key: u64,
        cf: &CompiledFilter,
        sm_ctx: &pd_stats::ExportStageMysteryCtx,
        hand: &pd_model::HandRec,
        players: &[pd_model::PlayerHandRec],
    ) -> ApiResult<Option<u64>> {
        let need_player_or_dec =
            cf.has_player_level_filters() || cf.has_decision_stack_filter();
        let need_stage_x = sm_ctx.has_stage_x();
        let seat_passes = |p: &pd_model::PlayerHandRec| -> ApiResult<bool> {
            if need_player_or_dec && !export_hand_matches_filter(seg, hand, p, cf)? {
                return Ok(false);
            }
            if need_stage_x
                && !seg.try_with_hand_events(hand, |evs| {
                    pd_stats::hand_passes_stage_x(sm_ctx, seg, hand, p, evs, cf)
                })?
            {
                return Ok(false);
            }
            Ok(true)
        };
        if let Some(&pid) = self.local_uid_best_pid.get(&hand_uid) {
            if let Some(p) = players.iter().find(|r| r.player_id == pid) {
                if seat_passes(p)? {
                    return Ok(Some(pid));
                }
            } else if !need_player_or_dec && !need_stage_x {
                return Ok(Some(pid));
            }
        }
        if dedup_key != 0 {
            if let Some(nicks) = self.cab_by_dedup.get(&dedup_key) {
                for p in players {
                    if !seat_passes(p)? {
                        continue;
                    }
                    let pname = db.player_name(p.player_id).map(|(_, n)| n);
                    let is_hero = (p.preflop_flags & pf_flags::IS_HERO) != 0;
                    let allow_hero =
                        is_hero || pname.is_some_and(|n| n.trim().eq_ignore_ascii_case("Hero"));
                    let want = self.want_hero_nick.as_deref().or(pname);
                    let other_seat_nicks = collect_other_seat_nicks(
                        players,
                        p.player_id,
                        want,
                        |pid| db.player_name(pid).map(|(_, n)| n.to_string()),
                    );
                    if nicks.iter().any(|rn| {
                        bulochka_nick_matches_strict_excluding(
                            rn,
                            want,
                            allow_hero,
                            &other_seat_nicks,
                        )
                        .is_some()
                    }) {
                        return Ok(Some(p.player_id));
                    }
                }
            }
        }
        Ok(None)
    }
}

#[cfg(feature = "cloud")]
fn build_vychitka_db_matcher(
    state: &AppState,
    db: &Database,
    hero_pids_opt: Option<&[u64]>,
    req: &ExportHandsFilterRequest,
    zone: &str,
) -> ApiResult<VychitkaDbMatcher> {
    let mut local_uids_for_pid: HashMap<u64, HashSet<u64>> = HashMap::new();
    let mut local_uid_best_pid: HashMap<u64, u64> = HashMap::new();

    if hero_pids_opt.is_none_or(|p| !p.is_empty()) {
        let mut offset = 0usize;
        const PAGE: usize = 10_000;
        loop {
            let (total, rows) = db.list_bulochka_hand_evals_for_players(
                hero_pids_opt,
                Some(zone),
                req.vychitka_topic.as_deref(),
                req.vychitka_street.as_deref(),
                req.vychitka_only_unreviewed,
                req.vychitka_only_starred,
                PAGE,
                offset,
            )?;
            let got = rows.len();
            for r in rows {
                local_uids_for_pid
                    .entry(r.hero_player_id)
                    .or_default()
                    .insert(r.hand_uid);
                local_uid_best_pid
                    .entry(r.hand_uid)
                    .or_insert(r.hero_player_id);
            }
            offset += got;
            if got == 0 || (offset as u64) >= total {
                break;
            }
        }
    }

    let mut cab_by_dedup: HashMap<u64, Vec<String>> = HashMap::new();
    let scope_key = cabinet_scope_key_from_state(state, req.vychitka_player.as_deref())?;
    let cab_rows = {
        let store = state
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        store.list_eval_filter_rows(
            scope_key.as_deref(),
            Some(zone),
            req.vychitka_topic.as_deref(),
            req.vychitka_street.as_deref(),
            req.vychitka_hero_nick.as_deref(),
            req.vychitka_only_unreviewed,
            req.vychitka_only_starred,
        )?
    };
    for r in cab_rows {
        if r.dedup_key != 0 {
            cab_by_dedup
                .entry(r.dedup_key)
                .or_default()
                .push(r.hero_nick.clone());
        }
        if !r.room_hand_id.trim().is_empty() {
            for dk in candidate_dedup_keys_for_remote_hand(Some(&r.room), &r.room_hand_id) {
                if dk != 0 {
                    cab_by_dedup
                        .entry(dk)
                        .or_default()
                        .push(r.hero_nick.clone());
                }
            }
        }
    }

    Ok(VychitkaDbMatcher {
        local_uids_for_pid,
        local_uid_best_pid,
        cab_by_dedup,
        want_hero_nick: req
            .vychitka_hero_nick
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    })
}

#[cfg(feature = "cloud")]
fn db_has_any_vychitka_evals(state: &AppState, db: &Database, player_scope: Option<&str>) -> bool {
    if db
        .list_bulochka_hand_evals_for_players(None, Some("all"), None, None, false, false, 1, 0)
        .is_ok_and(|(t, _)| t > 0)
    {
        return true;
    }
    let scope = cabinet_scope_key_from_state(state, player_scope)
        .ok()
        .flatten();
    state
        .bulochka_cabinet
        .lock()
        .ok()
        .is_some_and(|st| st.has_any_evals(scope.as_deref()))
}

#[cfg(not(feature = "cloud"))]
fn db_has_any_vychitka_evals(_state: &AppState, _db: &Database, _player_scope: Option<&str>) -> bool {
    false
}

#[cfg(feature = "cloud")]
fn cabinet_matches_optional_filter(
    rec: &BulochkaCabinetMistakeRecord,
    rooms_filter: &[Room],
    qf: &QueryFilter,
) -> bool {
    let ts = if rec.timestamp_utc > 0 {
        rec.timestamp_utc
    } else {
        rec.updated_at
    };
    if let Some(min_ts) = qf.min_timestamp_utc {
        if ts < min_ts {
            return false;
        }
    }
    if let Some(max_ts) = qf.max_timestamp_utc {
        if ts > max_ts {
            return false;
        }
    }
    if !rooms_filter.is_empty() {
        let Some(r) = parse_remote_room(Some(&rec.room)) else {
            return false;
        };
        if !rooms_filter.contains(&r) {
            return false;
        }
    }
    true
}

fn export_hand_matches_filter(
    seg: &pd_storage::SegmentReader,
    hand: &pd_model::HandRec,
    player: &pd_model::PlayerHandRec,
    cf: &CompiledFilter,
) -> ApiResult<bool> {
    if !cf.matches_hand(hand, player) {
        return Ok(false);
    }
    if cf.has_decision_stack_filter() {
        let ok = seg.try_with_hand_events(hand, |evs| {
            pd_stats::hand_matches_decision_stacks(hand, player, evs, cf)
        })?;
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

fn build_export_plan(
    state: &AppState,
    req: &ExportHandsFilterRequest,
    limit: ExportPlanLimit,
) -> ApiResult<ExportPlan> {
    build_export_plan_cancellable(state, req, limit, &|| false)
}

fn build_export_plan_cancellable(
    state: &AppState,
    req: &ExportHandsFilterRequest,
    limit: ExportPlanLimit,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> ApiResult<ExportPlan> {
    let qf = build_query_filter(req.filter.as_ref())?;
    build_export_plan_with_qf(state, req, qf, limit, is_cancelled)
}

fn build_export_plan_with_qf(
    state: &AppState,
    req: &ExportHandsFilterRequest,
    qf: pd_stats::QueryFilter,
    limit: ExportPlanLimit,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> ApiResult<ExportPlan> {
    let mode = ExportSourceMode::parse(req.source_mode.as_deref())?;
    let count_only = matches!(limit, ExportPlanLimit::CountOnly);
    let max_cap = match limit {
        ExportPlanLimit::Capped(c) => Some(c),
        ExportPlanLimit::Full | ExportPlanLimit::CountOnly => None,
    };

    #[cfg(not(feature = "cloud"))]
    {
        let has_vychitka_filter = mode == ExportSourceMode::Cabinet
            || normalize_zone_param(req.vychitka_zone.as_deref()).is_some()
            || req.vychitka_street.as_deref().is_some_and(|s| !s.trim().is_empty())
            || req.vychitka_topic.as_deref().is_some_and(|s| !s.trim().is_empty())
            || req.vychitka_hero_nick.as_deref().is_some_and(|s| !s.trim().is_empty())
            || req.vychitka_player.as_deref().is_some_and(|s| !s.trim().is_empty())
            || req.vychitka_only_unreviewed
            || req.vychitka_only_starred;
        if has_vychitka_filter {
            return Err(ApiError::bad_request(
                "Vychitka / cloud cabinet export is disabled in Offline edition",
            ));
        }
    }

    #[cfg(feature = "cloud")]
    if mode == ExportSourceMode::Cabinet {
        let scope_key = cabinet_scope_key_from_state(state, req.vychitka_player.as_deref())?;
        let label = match req
            .vychitka_hero_nick
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(nick) => format!("Вычитка · Кабинет ({nick})"),
            None => "Вычитка · Кабинет".to_string(),
        };
        let Some(scope) = scope_key else {
            return Ok(if count_only {
                ExportPlan::CountOnly {
                    count: 0,
                    subject_label: "Вычитка · Кабинет".to_string(),
                    source_mode: mode,
                    has_vychitka_evals: false,
                    db_uuid: None,
                    db_snapshot_sig: None,
                }
            } else {
                ExportPlan::Cabinet {
                    items: Vec::new(),
                    subject_label: "Вычитка · Кабинет".to_string(),
                    has_vychitka_evals: false,
                }
            });
        };
        let zone = normalize_zone_param(req.vychitka_zone.as_deref()).unwrap_or("20");
        let rooms_filter = qf.rooms.clone();
        let store = state
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        let mut items = Vec::new();
        let mut count = 0u64;
        let mut offset = 0usize;
        const PAGE: usize = 10_000;
        let mut any_total = 0u64;
        'cab_loop: loop {
            let (total, rows) = store.list_cabinet_mistakes(
                &scope,
                Some(zone),
                req.vychitka_topic.as_deref(),
                req.vychitka_street.as_deref(),
                req.vychitka_hero_nick.as_deref(),
                req.vychitka_only_unreviewed,
                req.vychitka_only_starred,
                PAGE,
                offset,
            )?;
            any_total = any_total.max(total);
            let got = rows.len();
            for (rec, _) in rows {
                if rec.raw_text.trim().is_empty() {
                    continue;
                }
                if !cabinet_matches_optional_filter(&rec, &rooms_filter, &qf) {
                    continue;
                }
                count += 1;
                if !count_only {
                    let ts = if rec.timestamp_utc > 0 {
                        rec.timestamp_utc
                    } else {
                        rec.updated_at
                    };
                    items.push(CabinetMatchItem {
                        remote_hand_id: rec.remote_hand_id,
                        hero_nick: rec.hero_nick,
                        timestamp_utc: ts,
                        raw_text: rec.raw_text,
                    });
                }
                if max_cap.is_some_and(|cap| count >= cap as u64) {
                    break 'cab_loop;
                }
            }
            offset += got;
            if got == 0 || (offset as u64) >= total {
                break;
            }
        }
        if count_only {
            return Ok(ExportPlan::CountOnly {
                count,
                subject_label: label,
                source_mode: mode,
                has_vychitka_evals: any_total > 0,
                db_uuid: None,
                db_snapshot_sig: None,
            });
        }
        items.sort_by(|a, b| {
            a.timestamp_utc
                .cmp(&b.timestamp_utc)
                .then_with(|| a.remote_hand_id.cmp(&b.remote_hand_id))
        });
        return Ok(ExportPlan::Cabinet {
            items,
            subject_label: label,
            has_vychitka_evals: any_total > 0,
        });
    }

    let (db_path, db_arc) = state.active_db()?;
    let db_arc_for_plan = Arc::clone(&db_arc);
    let db = db_arc
        .read()
        .map_err(|_| ApiError::internal("db lock poisoned"))?;
    let db_uuid = db.db_uuid().to_string();
    let db_sig = db.db_snapshot_sig();
    check_expected_db_snapshot(req, &db_uuid, &db_sig)?;
    if mode == ExportSourceMode::PotReport {
        let Some(pot_req) = req.pot_report_req.as_ref() else {
            return Err(ApiError::bad_request(
                "pot_report_req обязателен для режима экспорта 'pot_report'",
            ));
        };
        let spec = crate::handlers_research::build_pot_report_spec(pot_req)?;
        let (subject, subject_label) = resolve_subject_global(state, &db, &pot_req.subject)?;
        let emit_target_pid = subject.explicit_members().is_some();
        let has_vychitka_evals =
            db_has_any_vychitka_evals(state, &db, req.vychitka_player.as_deref());
        let db_path_str = strip_windows_unc_prefix_str(&db_path.display().to_string());
        let pots_key =
            crate::handlers_research::pots_report_cache_key(&db_path_str, &db_sig, &subject, &spec);
        let cached_idx =
            if crate::handlers_research::index_supports_drill(&spec, req.pot_drill.as_ref()) {
                state
                    .pots_report_index_cache
                    .lock()
                    .ok()
                    .and_then(|mut c| c.get(&pots_key))
            } else {
                None
            };
        let (pot_hands, count) = if let Some(idx) = cached_idx {
            pd_stats::collect_cached_pot_export_hands(
                &idx,
                req.pot_drill.as_ref(),
                emit_target_pid,
                count_only,
                max_cap,
            )
        } else {
            let is_cancelled_wrap = || is_cancelled();
            pd_stats::collect_pot_report_export_hands_cancellable(
                &db,
                &subject,
                &spec,
                req.pot_drill.as_ref(),
                count_only,
                max_cap,
                &is_cancelled_wrap,
            )?
        };
        if count_only {
            return Ok(ExportPlan::CountOnly {
                count,
                subject_label,
                source_mode: mode,
                has_vychitka_evals,
                db_uuid: Some(db_uuid),
                db_snapshot_sig: Some(db_sig),
            });
        }
        let mut items: Vec<DbMatchItem> = pot_hands
            .into_iter()
            .map(|h| DbMatchItem {
                hand_uid: h.hand_uid,
                target_player_id: h.target_player_id,
                timestamp_utc: h.timestamp_utc,
            })
            .collect();
        items.sort_unstable_by(|a, b| {
            a.timestamp_utc
                .cmp(&b.timestamp_utc)
                .then_with(|| a.hand_uid.cmp(&b.hand_uid))
        });
        return Ok(ExportPlan::Db {
            items,
            subject_label,
            source_mode: mode,
            has_vychitka_evals,
            db_uuid,
            db_snapshot_sig: db_sig,
            db_path,
            db_arc: db_arc_for_plan,
        });
    }

    let subj_spec = req.subject.as_ref().unwrap_or(&SubjectSpec::All);
    let (subject, subject_label) = resolve_subject_global(state, &db, subj_spec)?;
    let has_vychitka_evals = db_has_any_vychitka_evals(state, &db, req.vychitka_player.as_deref());

    if mode == ExportSourceMode::HandUids {
        let req_uids = req.hand_uids.as_deref().unwrap_or(&[]);
        if req_uids.len() > MAX_EXPLICIT_UIDS {
            return Err(ApiError::bad_request(format!(
                "слишком много hand_uids для ручного списка: {} (максимум {MAX_EXPLICIT_UIDS})",
                req_uids.len()
            )));
        }
        let target_members: Option<HashMap<u64, Vec<pd_stats::AliasMember>>> =
            subject.explicit_members().map(|members| {
                let mut by_pid: HashMap<u64, Vec<pd_stats::AliasMember>> =
                    HashMap::with_capacity(members.len());
                for m in members {
                    by_pid.entry(m.player_id).or_default().push(m);
                }
                by_pid
            });
        let cf = qf.compile(&subject);
        let tombstoned = db.tombstoned_uploads();
        let sm_ctx = pd_stats::resolve_export_stage_mystery_ctx(
            &db,
            &subject,
            &cf,
            tombstoned,
            Some(is_cancelled),
        )?;
        let overlays = db.card_overlay_view();
        let touches_mutable_flags = ((cf.hand_flags_all | cf.hand_flags_none)
            & pd_stats::CompiledFilter::EV_OVERLAY_MUTABLE_HAND_FLAGS)
            != 0;
        let apply_ev_flags = touches_mutable_flags && db.has_live_ev_overlays();
        let mut seen = HashSet::with_capacity(req_uids.len());
        let mut items = if count_only {
            Vec::new()
        } else {
            Vec::with_capacity(max_cap.unwrap_or(req_uids.len()).min(req_uids.len()))
        };
        let mut count = 0u64;
        let mut hp_blk_cache = HashMap::new();
        let mut room_cache: HashMap<u64, u8> = HashMap::new();
        for &uid in req_uids {
            if uid == 0 || !seen.insert(uid) {
                continue;
            }
            let Some((seg, local_idx, hand)) = find_live_hand_header(&db, tombstoned, uid) else {
                continue;
            };
            let mut hand_buf = hand;
            if apply_ev_flags {
                overlays.apply_ev_to_hand_flags(&mut hand_buf);
            }
            if !cf.matches_hand_header(&hand_buf) {
                continue;
            }
            if !pd_stats::hand_passes_mystery_phase(&sm_ctx, seg, &hand_buf, local_idx, &cf) {
                continue;
            }
            let mut players = seg.try_hand_players_cached(local_idx, &mut hp_blk_cache)?;
            for p in &players {
                db.validate_player_room_cached(
                    &mut room_cache,
                    p.player_id,
                    hand_buf.room_id,
                    "export_preview",
                )?;
            }
            let mut target_pid = None;
            if target_members.is_some()
                || cf.has_player_level_filters()
                || cf.has_decision_stack_filter()
                || sm_ctx.has_stage_x()
            {
                for p in &mut players {
                    overlays.apply_hand(&mut hand_buf, p);
                }
                let mut matched_pid = None;
                for p in &players {
                    let member_ok = target_members.as_ref().is_none_or(|by_pid| {
                        by_pid.get(&p.player_id).is_some_and(|ms| {
                            ms.iter().any(|m| m.matches_timestamp(hand_buf.timestamp_utc))
                        })
                    });
                    if member_ok
                        && export_hand_matches_filter(seg, &hand_buf, p, &cf)?
                        && (!sm_ctx.has_stage_x()
                            || seg.try_with_hand_events(&hand_buf, |evs| {
                                pd_stats::hand_passes_stage_x(&sm_ctx, seg, &hand_buf, p, evs, &cf)
                            })?)
                    {
                        matched_pid = Some(p.player_id);
                        break;
                    }
                }
                let Some(pid) = matched_pid else {
                    continue;
                };
                target_pid = Some(pid);
            }
            count += 1;
            if !count_only {
                items.push(DbMatchItem {
                    hand_uid: uid,
                    target_player_id: target_pid.and_then(std::num::NonZeroU64::new),
                    timestamp_utc: hand.timestamp_utc,
                });
            }
            if max_cap.is_some_and(|cap| count >= cap as u64) {
                break;
            }
        }
        if count_only {
            return Ok(ExportPlan::CountOnly {
                count,
                subject_label,
                source_mode: mode,
                has_vychitka_evals,
                db_uuid: Some(db_uuid),
                db_snapshot_sig: Some(db_sig),
            });
        }
        items.sort_by(|a, b| {
            a.timestamp_utc
                .cmp(&b.timestamp_utc)
                .then_with(|| a.hand_uid.cmp(&b.hand_uid))
        });
        return Ok(ExportPlan::Db {
            items,
            subject_label,
            source_mode: mode,
            has_vychitka_evals,
            db_uuid,
            db_snapshot_sig: db_sig,
            db_path,
            db_arc: db_arc_for_plan,
        });
    }

    // ExportSourceMode::Db
    let cf = qf.compile(&subject);
    if cf.impossible {
        return Ok(if count_only {
            ExportPlan::CountOnly {
                count: 0,
                subject_label,
                source_mode: mode,
                has_vychitka_evals,
                db_uuid: Some(db_uuid),
                db_snapshot_sig: Some(db_sig),
            }
        } else {
            ExportPlan::Db {
                items: Vec::new(),
                subject_label,
                source_mode: mode,
                has_vychitka_evals,
                db_uuid,
                db_snapshot_sig: db_sig,
                db_path,
                db_arc: db_arc_for_plan,
            }
        });
    }

    let zone_opt = normalize_zone_param(req.vychitka_zone.as_deref());
    let members = subject.explicit_members();
    #[cfg(feature = "cloud")]
    let vychitka_matcher = if let Some(zone) = zone_opt {
        let hero_pids: Option<Vec<u64>> = members
            .as_ref()
            .map(|ms| ms.iter().map(|m| m.player_id).collect());
        let matcher = build_vychitka_db_matcher(state, &db, hero_pids.as_deref(), req, zone)?;
        if matcher.is_empty_eval_store() {
            return Ok(if count_only {
                ExportPlan::CountOnly {
                    count: 0,
                    subject_label,
                    source_mode: mode,
                    has_vychitka_evals,
                    db_uuid: Some(db_uuid),
                    db_snapshot_sig: Some(db_sig),
                }
            } else {
                ExportPlan::Db {
                    items: Vec::new(),
                    subject_label,
                    source_mode: mode,
                    has_vychitka_evals,
                    db_uuid,
                    db_snapshot_sig: db_sig,
                    db_path,
                    db_arc: db_arc_for_plan,
                }
            });
        }
        Some(matcher)
    } else {
        None
    };
    #[cfg(not(feature = "cloud"))]
    let _ = zone_opt;

    let track_seen = !count_only || members.as_ref().is_some_and(|m| m.len() > 1);
    let mut seen_uids: HashSet<u64> = HashSet::new();
    let mut items: Vec<DbMatchItem> = Vec::new();
    let mut count = 0u64;
    let tombstoned = db.tombstoned_uploads();
    let sm_ctx = pd_stats::resolve_export_stage_mystery_ctx(
        &db,
        &subject,
        &cf,
        tombstoned,
        Some(is_cancelled),
    )?;
    let overlays = db.card_overlay_view();
    let has_card_overlays = db.has_overlays();
    let touches_mutable_flags = ((cf.hand_flags_all | cf.hand_flags_none)
        & pd_stats::CompiledFilter::EV_OVERLAY_MUTABLE_HAND_FLAGS)
        != 0;
    let apply_ev_flags = touches_mutable_flags && db.has_live_ev_overlays();

    if let Some(member_list) = members {
        let member_names: Vec<(&pd_stats::AliasMember, Option<String>)> = member_list
            .iter()
            .map(|m| {
                let pname = db.player_name_owned(m.player_id).map(|(_, n)| n);
                (m, pname)
            })
            .collect();
        let has_tombstones = !tombstoned.is_empty();
        'members_seg: for seg in db.segments() {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                continue;
            }
            if !cf.segment_may_match(hdr) {
                continue;
            }
            if sm_ctx.has_stage_x() && !seg.has_tournament_hashes() {
                continue;
            }
            let hands = seg.hands();
            for (m, player_name) in &member_names {
                #[cfg(not(feature = "cloud"))]
                let _ = player_name;
                if seg.checked_player_csr_entry_for_scan(m.player_id)?.is_none() {
                    continue;
                }
                let recs = db.read_multi_player_hands_checked(
                    seg,
                    &[(m.player_id, m.min_timestamp_utc, m.max_timestamp_utc)],
                    0,
                    false,
                    None,
                    |raw_rec, _, _| {
                        if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                            return false;
                        }
                        let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                            return false;
                        };
                        m.matches_timestamp(hand.timestamp_utc)
                            && pd_stats::hand_passes_mystery_phase(
                                &sm_ctx,
                                seg,
                                hand,
                                raw_rec.hand_local_idx,
                                &cf,
                            )
                            && cf.matches_hand_pre_overlay(hand, raw_rec)
                    },
                )?;
                for raw_rec in recs {
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        continue;
                    };
                    let mut hand_buf = *hand;
                    let mut rec = raw_rec;
                    if apply_ev_flags
                        || (cf.only_with_hole_cards && has_card_overlays && rec.hole_len == 0)
                    {
                        overlays.apply_hand(&mut hand_buf, &mut rec);
                    }
                    if !cf.matches_overlay_hand_flags(hand_buf.flags) {
                        continue;
                    }
                    if cf.only_with_hole_cards && rec.hole_len == 0 {
                        continue;
                    }
                    if (cf.has_decision_stack_filter() || sm_ctx.has_stage_x())
                        && !seg.try_with_hand_events(&hand_buf, |evs| {
                            (!cf.has_decision_stack_filter()
                                || pd_stats::hand_matches_decision_stacks(&hand_buf, &rec, evs, &cf))
                                && pd_stats::hand_passes_stage_x(&sm_ctx, seg, &hand_buf, &rec, evs, &cf)
                        })?
                    {
                        continue;
                    }
                    #[cfg(feature = "cloud")]
                    if let Some(ref vm) = vychitka_matcher {
                        let is_hero = (rec.preflop_flags & pf_flags::IS_HERO) != 0;
                        if !vm.matches_player_hand(
                            &db,
                            hand.hand_uid,
                            hand.dedup_key,
                            m.player_id,
                            player_name.as_deref(),
                            is_hero,
                        ) {
                            continue;
                        }
                    }
                    if !track_seen || seen_uids.insert(hand.hand_uid) {
                        count += 1;
                        if !count_only {
                            items.push(DbMatchItem {
                                hand_uid: hand.hand_uid,
                                target_player_id: std::num::NonZeroU64::new(m.player_id),
                                timestamp_utc: hand.timestamp_utc,
                            });
                        }
                        if max_cap.is_some_and(|cap| count >= cap as u64) {
                            break 'members_seg;
                        }
                    }
                }
            }
        }
    } else {
        let has_tombstones = !tombstoned.is_empty();
        let need_players = cf.has_player_level_filters()
            || cf.has_decision_stack_filter()
            || sm_ctx.has_stage_x()
            || {
                #[cfg(feature = "cloud")]
                { vychitka_matcher.is_some() }
                #[cfg(not(feature = "cloud"))]
                { false }
            };
        let mut all_hp_blk_cache = HashMap::new();
        let mut all_room_cache: HashMap<u64, u8> = HashMap::new();
        'all_seg: for seg in db.segments() {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                continue;
            }
            if !cf.segment_may_match(hdr) {
                continue;
            }
            if sm_ctx.has_stage_x() && !seg.has_tournament_hashes() {
                continue;
            }
            let hands = seg.hands();
            let single_room = hands
                .first()
                .map(|h| h.room_id)
                .filter(|&r| hands.iter().all(|h| h.room_id == r));
            if !need_players && hands.len() > 2048 {
                if let Some(_rid) = single_room {
                    let _ = seg.checked_hand_players_index()?;
                    seg.ensure_all_player_hands_valid_streaming()?;
                    for (idx, hand) in hands.iter().enumerate() {
                        if has_tombstones && tombstoned.contains(&hand.upload_id) {
                            continue;
                        }
                        if !cf.matches_hand_header(hand) && !apply_ev_flags {
                            continue;
                        }
                        let mut hand_buf = *hand;
                        if apply_ev_flags {
                            overlays.apply_ev_to_hand_flags(&mut hand_buf);
                            if !cf.matches_hand_header(&hand_buf) {
                                continue;
                            }
                        }
                        if !pd_stats::hand_passes_mystery_phase(
                            &sm_ctx,
                            seg,
                            &hand_buf,
                            idx as u32,
                            &cf,
                        ) {
                            continue;
                        }
                        if !track_seen || seen_uids.insert(hand.hand_uid) {
                            count += 1;
                            if !count_only {
                                items.push(DbMatchItem {
                                    hand_uid: hand.hand_uid,
                                    target_player_id: None,
                                    timestamp_utc: hand.timestamp_utc,
                                });
                            }
                            if max_cap.is_some_and(|cap| count >= cap as u64) {
                                break 'all_seg;
                            }
                        }
                    }
                    continue;
                }
            }
            for (idx, hand) in hands.iter().enumerate() {
                if has_tombstones && tombstoned.contains(&hand.upload_id) {
                    continue;
                }
                let mut hand_buf = *hand;
                if apply_ev_flags {
                    overlays.apply_ev_to_hand_flags(&mut hand_buf);
                }
                if !cf.matches_hand_header(&hand_buf) {
                    continue;
                }
                if !pd_stats::hand_passes_mystery_phase(&sm_ctx, seg, &hand_buf, idx as u32, &cf) {
                    continue;
                }
                let mut players = seg.try_hand_players_cached(idx as u32, &mut all_hp_blk_cache)?;
                for p in &players {
                    db.validate_player_room_cached(
                        &mut all_room_cache,
                        p.player_id,
                        hand_buf.room_id,
                        "export_preview",
                    )?;
                }
                let target_pid = if need_players {
                    for p in &mut players {
                        overlays.apply_hand(&mut hand_buf, p);
                    }
                    #[cfg(feature = "cloud")]
                    if let Some(ref vm) = vychitka_matcher {
                        let Some(pid) = vm.find_matching_seat_for_hand(
                            &db,
                            seg,
                            hand_buf.hand_uid,
                            hand_buf.dedup_key,
                            &cf,
                            &sm_ctx,
                            &hand_buf,
                            &players,
                        )? else {
                            continue;
                        };
                        Some(pid)
                    } else {
                        let mut matched_pid = None;
                        for p in &players {
                            if export_hand_matches_filter(seg, &hand_buf, p, &cf)?
                                && (!sm_ctx.has_stage_x()
                                    || seg.try_with_hand_events(&hand_buf, |evs| {
                                        pd_stats::hand_passes_stage_x(&sm_ctx, seg, &hand_buf, p, evs, &cf)
                                    })?)
                            {
                                matched_pid = Some(p.player_id);
                                break;
                            }
                        }
                        let Some(pid) = matched_pid else {
                            continue;
                        };
                        Some(pid)
                    }
                    #[cfg(not(feature = "cloud"))]
                    {
                        let mut matched_pid = None;
                        for p in &players {
                            if export_hand_matches_filter(seg, &hand_buf, p, &cf)?
                                && (!sm_ctx.has_stage_x()
                                    || seg.try_with_hand_events(&hand_buf, |evs| {
                                        pd_stats::hand_passes_stage_x(&sm_ctx, seg, &hand_buf, p, evs, &cf)
                                    })?)
                            {
                                matched_pid = Some(p.player_id);
                                break;
                            }
                        }
                        let Some(pid) = matched_pid else {
                            continue;
                        };
                        Some(pid)
                    }
                } else {
                    None
                };
                if !track_seen || seen_uids.insert(hand.hand_uid) {
                    count += 1;
                    if !count_only {
                        items.push(DbMatchItem {
                            hand_uid: hand.hand_uid,
                            target_player_id: target_pid.and_then(std::num::NonZeroU64::new),
                            timestamp_utc: hand.timestamp_utc,
                        });
                    }
                    if max_cap.is_some_and(|cap| count >= cap as u64) {
                        break 'all_seg;
                    }
                }
            }
        }
    }

    if count_only {
        return Ok(ExportPlan::CountOnly {
            count,
            subject_label,
            source_mode: mode,
            has_vychitka_evals,
            db_uuid: Some(db_uuid),
            db_snapshot_sig: Some(db_sig),
        });
    }

    items.sort_by(|a, b| {
        a.timestamp_utc
            .cmp(&b.timestamp_utc)
            .then_with(|| a.hand_uid.cmp(&b.hand_uid))
    });

    Ok(ExportPlan::Db {
        items,
        subject_label,
        source_mode: mode,
        has_vychitka_evals,
        db_uuid,
        db_snapshot_sig: db_sig,
        db_path,
        db_arc: db_arc_for_plan,
    })
}

fn find_live_hand_header<'a>(
    db: &'a Database,
    tombstoned: &HashSet<u32>,
    hand_uid: u64,
) -> Option<(&'a pd_storage::SegmentReader, u32, pd_model::HandRec)> {
    for seg in db.segments().iter().rev() {
        let Some((first_uid, last_uid)) = seg.hand_uid_range() else {
            continue;
        };
        if hand_uid < first_uid || hand_uid > last_uid {
            continue;
        }
        let hands = seg.hands();
        if let Ok(idx) = hands.binary_search_by_key(&hand_uid, |h| h.hand_uid) {
            let hand = hands[idx];
            if tombstoned.contains(&hand.upload_id) {
                return None;
            }
            return Some((seg, idx as u32, hand));
        }
    }
    None
}

fn format_utc_day_filename(ts: i64) -> String {
    if ts <= 0 {
        return "unknown-date.txt".to_string();
    }
    DateTime::<Utc>::from_timestamp(ts, 0)
        .map(|dt| format!("{}.txt", dt.format("%Y-%m-%d")))
        .unwrap_or_else(|| "unknown-date.txt".to_string())
}

struct WriteStats {
    exported: u64,
    skipped: u64,
    bytes_written: u64,
    files_written: u32,
}

fn stream_write_export<W, FProgress>(
    writer: W,
    _state: &AppState,
    plan: &ExportPlan,
    hh_opts: ExportHhOptions,
    output_mode: ExportOutputMode,
    chunk_size: usize,
    is_cancelled: &dyn Fn() -> bool,
    mut on_progress: FProgress,
) -> Result<WriteStats, String>
where
    W: Write + Seek,
    FProgress: FnMut(&WriteStats),
{
    let total_len = plan.len();
    let mut stats = WriteStats {
        exported: 0,
        skipped: 0,
        bytes_written: 0,
        files_written: if total_len > 0 && !output_mode.is_zip() {
            1
        } else {
            0
        },
    };

    enum Sink<S: Write + Seek> {
        Txt(BufWriter<S>),
        Zip(ZipWriter<BufWriter<S>>),
    }

    let mut sink = if output_mode.is_zip() {
        Sink::Zip(ZipWriter::new(BufWriter::with_capacity(256 * 1024, writer)))
    } else {
        Sink::Txt(BufWriter::with_capacity(256 * 1024, writer))
    };

    let zip_opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut current_day: Option<String> = None;
    let mut seen_days: HashSet<String> = HashSet::new();
    let mut current_chunk_idx: usize = 0;
    let mut in_chunk_count: usize = 0;
    let mut entry_has_hands = false;

    let mut write_hand_text = |ts: i64, trimmed: &str, stats: &mut WriteStats| -> Result<(), String> {
        match sink {
            Sink::Txt(ref mut w) => {
                if stats.exported > 0 {
                    w.write_all(b"\n\n\n").map_err(|e| e.to_string())?;
                    stats.bytes_written += 3;
                }
                let bytes = trimmed.as_bytes();
                w.write_all(bytes).map_err(|e| e.to_string())?;
                stats.bytes_written += bytes.len() as u64;
            }
            Sink::Zip(ref mut zw) => {
                let need_new_entry = match output_mode {
                    ExportOutputMode::ZipByDay => {
                        let day_name = format_utc_day_filename(ts);
                        current_day.as_deref() != Some(day_name.as_str())
                    }
                    ExportOutputMode::ZipChunks => {
                        current_chunk_idx == 0 || in_chunk_count >= chunk_size
                    }
                    ExportOutputMode::SingleTxt => false,
                };
                if need_new_entry {
                    let entry_name = match output_mode {
                        ExportOutputMode::ZipByDay => {
                            let mut day = format_utc_day_filename(ts);
                            if !seen_days.insert(day.clone()) {
                                // Should not happen since hands are sorted chronologically,
                                // but append suffix defensively if a timestamp repeats after break.
                                let stem = day.trim_end_matches(".txt").to_string();
                                let mut n = 2usize;
                                loop {
                                    let cand = format!("{stem}_{n}.txt");
                                    if seen_days.insert(cand.clone()) {
                                        day = cand;
                                        break;
                                    }
                                    n += 1;
                                }
                            }
                            current_day = Some(day.clone());
                            day
                        }
                        ExportOutputMode::ZipChunks => {
                            current_chunk_idx += 1;
                            in_chunk_count = 0;
                            format!("hands_{:03}.txt", current_chunk_idx)
                        }
                        ExportOutputMode::SingleTxt => unreachable!(),
                    };
                    zw.start_file(&entry_name, zip_opts)
                        .map_err(|e| format!("zip entry '{entry_name}' error: {e}"))?;
                    stats.files_written += 1;
                    entry_has_hands = false;
                }
                if entry_has_hands {
                    zw.write_all(b"\n\n\n").map_err(|e| e.to_string())?;
                    stats.bytes_written += 3;
                }
                let bytes = trimmed.as_bytes();
                zw.write_all(bytes).map_err(|e| e.to_string())?;
                stats.bytes_written += bytes.len() as u64;
                entry_has_hands = true;
                in_chunk_count += 1;
            }
        }
        stats.exported += 1;
        Ok(())
    };

    match plan {
        #[cfg(feature = "cloud")]
        ExportPlan::Cabinet { items, .. } => {
            for (idx, item) in items.iter().enumerate() {
                if (idx & 63) == 0 && is_cancelled() {
                    return Err("CANCELLED".to_string());
                }
                let formatted = format_raw_hh_with_options(
                    &item.raw_text,
                    Some(&item.hero_nick),
                    hh_opts,
                );
                let trimmed = formatted.trim();
                if trimmed.is_empty() {
                    stats.skipped += 1;
                } else {
                    write_hand_text(item.timestamp_utc, trimmed, &mut stats)?;
                }
                if ((idx + 1) & 127) == 0 {
                    on_progress(&stats);
                }
            }
        }
        ExportPlan::Db { items, db_arc, .. } => {
            // Batch read lock in chunks of 2048 when fast original-HH batch reading applies
            // (decompressed once per raw Zstd block instead of full per-hand `get_hand_by_uid`).
            let use_raw_batch = !hh_opts.force_ps_format && !hh_opts.anonymize;
            let batch_len = if use_raw_batch { 2048 } else { 256 };
            let mut pos = 0usize;
            while pos < items.len() {
                if is_cancelled() {
                    return Err("CANCELLED".to_string());
                }
                let end = (pos + batch_len).min(items.len());
                let slice = &items[pos..end];
                let db = db_arc
                    .read()
                    .map_err(|_| "db lock poisoned".to_string())?;
                if use_raw_batch {
                    let uids: Vec<u64> = slice.iter().map(|it| it.hand_uid).collect();
                    let raw_batch = db
                        .read_raw_hands_batch_for_export(&uids)
                        .map_err(|e| e.to_string())?;
                    for (item, raw_slot) in slice.iter().zip(raw_batch.into_iter()) {
                        match raw_slot {
                            None => {
                                stats.skipped += 1;
                            }
                            Some(Some(raw)) if !raw.trim().is_empty() => {
                                write_hand_text(item.timestamp_utc, raw.trim(), &mut stats)?;
                            }
                            Some(_) => {
                                let stored_opt = db
                                    .get_hand_by_uid(item.hand_uid)
                                    .map_err(|e| e.to_string())?;
                                let Some(stored) = stored_opt else {
                                    stats.skipped += 1;
                                    continue;
                                };
                                let hh = build_export_hh_with_options(
                                    &db,
                                    &stored,
                                    item.target_player_id.map(std::num::NonZeroU64::get),
                                    hh_opts,
                                );
                                let trimmed = hh.trim();
                                if trimmed.is_empty() {
                                    stats.skipped += 1;
                                } else {
                                    write_hand_text(item.timestamp_utc, trimmed, &mut stats)?;
                                }
                            }
                        }
                    }
                } else {
                    for item in slice {
                        let stored_opt = db
                            .get_hand_by_uid(item.hand_uid)
                            .map_err(|e| e.to_string())?;
                        let Some(stored) = stored_opt else {
                            stats.skipped += 1;
                            continue;
                        };
                        let hh = build_export_hh_with_options(
                            &db,
                            &stored,
                            item.target_player_id.map(std::num::NonZeroU64::get),
                            hh_opts,
                        );
                        let trimmed = hh.trim();
                        if trimmed.is_empty() {
                            stats.skipped += 1;
                        } else {
                            write_hand_text(item.timestamp_utc, trimmed, &mut stats)?;
                        }
                    }
                }
                drop(db);
                pos = end;
                on_progress(&stats);
            }
        }
        ExportPlan::CountOnly { .. } => {}
    }

    match sink {
        Sink::Txt(mut w) => {
            if stats.exported > 0 {
                w.write_all(b"\n").map_err(|e| e.to_string())?;
                stats.bytes_written += 1;
            }
            w.flush().map_err(|e| e.to_string())?;
        }
        Sink::Zip(zw) => {
            let mut bw = zw.finish().map_err(|e| format!("zip finish error: {e}"))?;
            bw.flush().map_err(|e| e.to_string())?;
        }
    }
    on_progress(&stats);
    Ok(stats)
}

fn norm_path_cmp(p: &Path) -> String {
    let cleaned = strip_windows_unc_prefix_str(&p.display().to_string());
    let norm = cleaned.replace('/', "\\");
    #[cfg(windows)]
    {
        norm.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        norm
    }
}

fn validate_export_output_path(
    raw: &str,
    active_db_path: Option<&Path>,
) -> ApiResult<(PathBuf, PathBuf, File, String)> {
    let no_nul = strip_nul(raw);
    let trimmed = no_nul.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(
            "укажите путь к файлу для сохранения экспорта",
        ));
    }
    let clean_str = strip_windows_unc_prefix_str(trimmed);
    let target = PathBuf::from(&clean_str);
    if target.is_dir() {
        return Err(ApiError::bad_request(format!(
            "указана папка вместо файла: '{}'",
            target.display()
        )));
    }
    let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(ApiError::bad_request(format!(
            "некорректный путь сохранения: '{}'",
            target.display()
        )));
    };
    if !parent.exists() || !parent.is_dir() {
        return Err(ApiError::bad_request(format!(
            "папка назначения не существует: '{}'",
            parent.display()
        )));
    }
    let canonical_target = parent
        .canonicalize()
        .map(|cp| cp.join(target.file_name().unwrap_or_default()))
        .unwrap_or_else(|_| target.clone());
    let inside_pddb = canonical_target.ancestors().any(|anc| {
        anc.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("pddb"))
    });
    let inside_active_db = active_db_path.is_some_and(|db_p| {
        let db_canon = db_p.canonicalize().unwrap_or_else(|_| db_p.to_path_buf());
        let db_norm = norm_path_cmp(&db_canon);
        let tgt_norm = norm_path_cmp(&canonical_target);
        let sep = if cfg!(windows) { '\\' } else { '/' };
        tgt_norm == db_norm || tgt_norm.starts_with(&format!("{db_norm}{sep}"))
    });
    if inside_pddb || inside_active_db {
        return Err(ApiError::bad_request(
            "нельзя сохранять экспорт внутрь каталога базы данных (.pddb)",
        ));
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let fname = target
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "export".to_string());
    let tmp_path = parent.join(format!(".{fname}.pdexport.{}.{stamp}.tmp", std::process::id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| {
            ApiError::bad_request(format!(
                "нет доступа для записи в '{}': {e}",
                target.display()
            ))
        })?;
    Ok((target, tmp_path, file, clean_str))
}

#[cfg(windows)]
fn replace_file_atomic_win32(tmp_path: &Path, target: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }
    let src_w: Vec<u16> = tmp_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst_w: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        let _ = std::fs::remove_file(tmp_path);
        return Err(format!(
            "не удалось сохранить итог в '{}': {err}",
            target.display()
        ));
    }
    Ok(())
}

fn finalize_atomic_export_file(tmp_path: &Path, target: &Path) -> Result<u64, String> {
    let bytes = std::fs::metadata(tmp_path).map(|m| m.len()).unwrap_or(0);
    #[cfg(windows)]
    {
        replace_file_atomic_win32(tmp_path, target)?;
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp_path, target).map_err(|e| {
            let _ = std::fs::remove_file(tmp_path);
            format!(
                "не удалось сохранить итог в '{}': {e}",
                target.display()
            )
        })?;
    }
    Ok(bytes)
}

fn check_expected_db_snapshot(
    req: &ExportHandsFilterRequest,
    db_uuid: &str,
    db_sig: &str,
) -> ApiResult<()> {
    if let Some(exp_uuid) = req
        .expected_db_uuid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if exp_uuid != db_uuid {
            return Err(ApiError::conflict(
                "Активная база данных была переключена — обновите предпросмотр экспорта",
            ));
        }
    }
    if let Some(exp_sig) = req
        .expected_db_snapshot_sig
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if exp_sig != db_sig {
            return Err(ApiError::conflict(
                "База данных обновилась после подсчёта — обновите предпросмотр экспорта",
            ));
        }
    }
    Ok(())
}

pub async fn preview_hands_export(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ExportHandsFilterRequest>,
) -> ApiResult<Json<ExportHandsPreviewResponse>> {
    let _ = ExportOutputMode::parse(req.output_mode.as_deref())?;
    let _ = parse_export_format(req.format.as_deref())?;
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(ApiError::cancelled("export preview cancelled by client"));
    }
    let state_cl = Arc::clone(&state);
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<ExportHandsPreviewResponse> {
        let _permit = permit;
        let is_aborted = || client_cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let plan = build_export_plan_cancellable(
            &state_cl,
            &req,
            ExportPlanLimit::CountOnly,
            &is_aborted,
        )?;
        Ok(plan.preview_dto(MAX_BROWSER_DOWNLOAD_HANDS))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(resp))
}

fn spawn_export_write_job(
    state: Arc<AppState>,
    job: Arc<ExportJobHandle>,
    plan: ExportPlan,
    tmp_file: File,
    tmp_path: PathBuf,
    target_path: PathBuf,
    hh_opts: ExportHhOptions,
    output_mode: ExportOutputMode,
    chunk_size: usize,
) {
    tokio::task::spawn_blocking(move || {
        job.update(|s| s.phase = "writing".to_string());
        let is_cancelled = || job.is_cancelled();
        let res = stream_write_export(
            tmp_file,
            &state,
            &plan,
            hh_opts,
            output_mode,
            chunk_size,
            &is_cancelled,
            |st| {
                job.update(|s| {
                    s.exported = st.exported;
                    s.skipped = st.skipped;
                    s.bytes_written = st.bytes_written;
                    s.files_written = st.files_written;
                });
            },
        );

        match res {
            Ok(st) => {
                if job.is_cancelled() {
                    let _ = std::fs::remove_file(&tmp_path);
                    mark_export_cancelled(&job);
                    return;
                }
                job.update(|s| s.phase = "finalizing".to_string());
                match finalize_atomic_export_file(&tmp_path, &target_path) {
                    Ok(actual_bytes) => {
                        let elapsed = job.started_at.elapsed().as_secs_f64();
                        job.update(|s| {
                            s.status = "done".to_string();
                            s.phase = "done".to_string();
                            s.exported = st.exported;
                            s.skipped = st.skipped;
                            s.bytes_written = actual_bytes.max(st.bytes_written);
                            s.files_written = st.files_written;
                            s.elapsed_sec = elapsed;
                        });
                    }
                    Err(msg) => mark_export_error(&job, msg),
                }
            }
            Err(msg) if msg == "CANCELLED" => {
                let _ = std::fs::remove_file(&tmp_path);
                mark_export_cancelled(&job);
            }
            Err(msg) => {
                let _ = std::fs::remove_file(&tmp_path);
                mark_export_error(&job, msg);
            }
        }
    });
}

pub async fn start_hands_export(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ExportHandsStartRequest>,
) -> ApiResult<Json<ExportJobStatusDto>> {
    let source_mode = ExportSourceMode::parse(req.query.source_mode.as_deref())?;
    let output_mode = ExportOutputMode::parse(req.query.output_mode.as_deref())?;
    let force_ps = parse_export_format(req.query.format.as_deref())?;
    let chunk_size = req.query.chunk_size.unwrap_or(10_000).clamp(100, 100_000);
    let hh_opts = ExportHhOptions {
        force_ps_format: force_ps || req.query.anonymize,
        anonymize: req.query.anonymize,
    };

    // Fast upfront validation for pot_report requests + snapshot drift guard before creating temp files / jobs.
    let mut pot_report_cache_miss = false;
    let active_db = state.active_db().ok().map(|(p, _)| p);
    if source_mode != ExportSourceMode::Cabinet {
        let (db_path, db_arc) = state.active_db()?;
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let db_uuid = db.db_uuid().to_string();
        let db_sig = db.db_snapshot_sig();
        check_expected_db_snapshot(&req.query, &db_uuid, &db_sig)?;
        if source_mode == ExportSourceMode::PotReport {
            let Some(pot_req) = req.query.pot_report_req.as_ref() else {
                return Err(ApiError::bad_request(
                    "pot_report_req обязателен для режима экспорта 'pot_report'",
                ));
            };
            let spec = crate::handlers_research::build_pot_report_spec(pot_req)?;
            let (subject, _) = resolve_subject_global(&state, &db, &pot_req.subject)?;
            let db_path_str = strip_windows_unc_prefix_str(&db_path.display().to_string());
            let pots_key = crate::handlers_research::pots_report_cache_key(
                &db_path_str,
                &db_sig,
                &subject,
                &spec,
            );
            let cache_hit = crate::handlers_research::index_supports_drill(
                &spec,
                req.query.pot_drill.as_ref(),
            ) && state
                .pots_report_index_cache
                .lock()
                .ok()
                .and_then(|mut c| c.get(&pots_key))
                .is_some();
            pot_report_cache_miss = !cache_hit;
        }
    }

    let (target_path, tmp_path, tmp_file, clean_target_str) =
        validate_export_output_path(&req.output_path, active_db.as_deref())?;

    // For pot_report cache MISS (potentially long full-DB scan), return a cancellable job immediately
    // so the UI disables double-clicks and lets the user cancel during scanning!
    if source_mode == ExportSourceMode::PotReport && pot_report_cache_miss {
        let job = state
            .export_jobs
            .create_job(0, clean_target_str, active_db.clone());
        job.update(|s| s.phase = "scanning".to_string());
        let initial = job.snapshot();
        let job_bg = Arc::clone(&job);
        let state_bg = Arc::clone(&state);
        let query_cl = req.query.clone();

        tokio::spawn(async move {
            let permit = match state_bg.heavy_query_sem.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => {
                    drop(tmp_file);
                    let _ = std::fs::remove_file(&tmp_path);
                    mark_export_error(&job_bg, "query semaphore closed".to_string());
                    return;
                }
            };
            if job_bg.is_cancelled() {
                drop(permit);
                drop(tmp_file);
                let _ = std::fs::remove_file(&tmp_path);
                mark_export_cancelled(&job_bg);
                return;
            }
            let state_plan = Arc::clone(&state_bg);
            let job_plan = Arc::clone(&job_bg);
            let plan_res = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let is_cancelled = || job_plan.is_cancelled();
                build_export_plan_cancellable(
                    &state_plan,
                    &query_cl,
                    ExportPlanLimit::Full,
                    &is_cancelled,
                )
            })
            .await;

            let plan = match plan_res {
                Ok(Ok(p)) => p,
                Ok(Err(e)) => {
                    drop(tmp_file);
                    let _ = std::fs::remove_file(&tmp_path);
                    if job_bg.is_cancelled() || e.status == StatusCode::from_u16(499).unwrap() {
                        mark_export_cancelled(&job_bg);
                    } else {
                        mark_export_error(&job_bg, e.message);
                    }
                    return;
                }
                Err(e) => {
                    drop(tmp_file);
                    let _ = std::fs::remove_file(&tmp_path);
                    mark_export_error(&job_bg, format!("join error: {e}"));
                    return;
                }
            };

            if job_bg.is_cancelled() {
                drop(tmp_file);
                let _ = std::fs::remove_file(&tmp_path);
                mark_export_cancelled(&job_bg);
                return;
            }

            let total_matched = plan.len();
            if total_matched == 0 {
                drop(tmp_file);
                let _ = std::fs::remove_file(&tmp_path);
                mark_export_error(
                    &job_bg,
                    "нет раздач, подходящих под выбранные фильтры".to_string(),
                );
                return;
            }

            job_bg.update(|s| {
                s.total_matched = total_matched;
                s.phase = "writing".to_string();
            });
            spawn_export_write_job(
                state_bg,
                job_bg,
                plan,
                tmp_file,
                tmp_path,
                target_path,
                hh_opts,
                output_mode,
                chunk_size,
            );
        });
        return Ok(Json(initial));
    }

    let state_plan = Arc::clone(&state);
    let query_cl = req.query.clone();
    let plan = match tokio::task::spawn_blocking(move || {
        build_export_plan(&state_plan, &query_cl, ExportPlanLimit::Full)
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            drop(tmp_file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        Err(e) => {
            drop(tmp_file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(ApiError::internal(format!("join error: {e}")));
        }
    };

    let total_matched = plan.len();
    if total_matched == 0 {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ApiError::bad_request(
            "нет раздач, подходящих под выбранные фильтры",
        ));
    }

    let job = state
        .export_jobs
        .create_job(total_matched, clean_target_str, plan.db_path().cloned());
    let initial = job.snapshot();
    spawn_export_write_job(
        Arc::clone(&state),
        Arc::clone(&job),
        plan,
        tmp_file,
        tmp_path,
        target_path,
        hh_opts,
        output_mode,
        chunk_size,
    );

    Ok(Json(initial))
}

fn mark_export_cancelled(job: &ExportJobHandle) {
    let elapsed = job.started_at.elapsed().as_secs_f64();
    job.update(|s| {
        s.status = "cancelled".to_string();
        s.phase = "cancelled".to_string();
        s.elapsed_sec = elapsed;
    });
}

fn mark_export_error(job: &ExportJobHandle, msg: String) {
    let elapsed = job.started_at.elapsed().as_secs_f64();
    job.update(|s| {
        s.status = "error".to_string();
        s.phase = "error".to_string();
        s.elapsed_sec = elapsed;
        s.error = Some(msg);
    });
}

pub async fn get_hands_export_job(
    State(state): State<Arc<AppState>>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Json<ExportJobStatusDto>> {
    let job = state
        .export_jobs
        .get(&job_id)
        .ok_or_else(|| ApiError::not_found(format!("export job '{job_id}' not found")))?;
    Ok(Json(job.snapshot()))
}

pub async fn cancel_hands_export_job(
    State(state): State<Arc<AppState>>,
    AxumPath(job_id): AxumPath<String>,
) -> ApiResult<Json<CancelExportJobResponse>> {
    let job = state
        .export_jobs
        .get(&job_id)
        .ok_or_else(|| ApiError::not_found(format!("export job '{job_id}' not found")))?;
    job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    Ok(Json(CancelExportJobResponse {
        job_id,
        cancelling: true,
        status: job.snapshot(),
    }))
}

pub async fn download_hands_export(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ExportHandsFilterRequest>,
) -> ApiResult<Response> {
    let output_mode = ExportOutputMode::parse(req.output_mode.as_deref())?;
    let force_ps = parse_export_format(req.format.as_deref())?;
    let chunk_size = req.chunk_size.unwrap_or(10_000).clamp(100, 100_000);
    let hh_opts = ExportHhOptions {
        force_ps_format: force_ps || req.anonymize,
        anonymize: req.anonymize,
    };

    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(ApiError::cancelled("export download cancelled by client"));
    }

    let state_cl = Arc::clone(&state);
    let (bytes, is_zip) = tokio::task::spawn_blocking(move || -> ApiResult<(Vec<u8>, bool)> {
        let _permit = permit;
        let is_aborted = || client_cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let plan = build_export_plan_cancellable(
            &state_cl,
            &req,
            ExportPlanLimit::Capped(MAX_BROWSER_DOWNLOAD_HANDS + 1),
            &is_aborted,
        )?;
        let n = plan.len();
        if n == 0 {
            return Err(ApiError::bad_request(
                "нет раздач, подходящих под выбранные фильтры",
            ));
        }
        if n > MAX_BROWSER_DOWNLOAD_HANDS as u64 {
            return Err(ApiError::bad_request(format!(
                "слишком много раздач для браузерного скачивания: более {MAX_BROWSER_DOWNLOAD_HANDS} (лимит {MAX_BROWSER_DOWNLOAD_HANDS}). Сузьте фильтры или используйте десктопное приложение."
            )));
        }
        let mut cursor = Cursor::new(Vec::<u8>::with_capacity((n as usize).saturating_mul(512).min(64 * 1024 * 1024)));
        stream_write_export(
            &mut cursor,
            &state_cl,
            &plan,
            hh_opts,
            output_mode,
            chunk_size,
            &is_aborted,
            |_| {},
        )
        .map_err(|msg| {
            if msg == "CANCELLED" {
                ApiError::cancelled("export download cancelled by client")
            } else {
                ApiError::internal(msg)
            }
        })?;
        Ok((cursor.into_inner(), output_mode.is_zip()))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let ext = if is_zip { "zip" } else { "txt" };
    let fname = format!("bulochka_hands.{ext}");
    let ctype = if is_zip {
        "application/zip"
    } else {
        "text/plain; charset=utf-8"
    };
    let mut resp = (StatusCode::OK, bytes).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{fname}\"")) {
        h.insert(header::CONTENT_DISPOSITION, cd);
    }
    Ok(resp)
}

pub async fn dialog_reveal_path(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RevealPathRequest>,
) -> ApiResult<Json<RevealPathResponse>> {
    let clean = strip_windows_unc_prefix_str(strip_nul(&req.path).trim());
    if clean.is_empty() {
        return Err(ApiError::bad_request("path must not be empty"));
    }
    let pb = PathBuf::from(&clean);
    if !pb.exists() {
        return Err(ApiError::bad_request(format!(
            "путь не найден: '{}'",
            pb.display()
        )));
    }
    // Never pop Explorer windows during headless / web / server-only runs without a desktop host.
    if state.window_host().is_none() {
        return Ok(Json(RevealPathResponse { ok: false }));
    }

    let ok = tokio::task::spawn_blocking(move || -> bool {
        #[cfg(windows)]
        {
            let mut cmd = std::process::Command::new("explorer.exe");
            if pb.is_dir() {
                cmd.arg(&pb);
            } else {
                cmd.arg(format!("/select,{}", pb.display()));
            }
            cmd.spawn().is_ok()
        }
        #[cfg(not(windows))]
        {
            let _ = pb;
            false
        }
    })
    .await
    .unwrap_or(false);

    Ok(Json(RevealPathResponse { ok }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "cloud")]
    #[test]
    fn v5089_round2_vychitka_db_matcher_rejects_villain_and_accepts_alias() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5089_export_matcher_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        let hh_59294 = "PokerStars Hand #2500059294: Tournament #2200059294, $30+$3 USD Hold'em No Limit - Level X (250/500) - 2025/05/01 01:44:45 UTC\nTable '2200059294 1' 6-max Seat #1 is the button\nSeat 1: 3a3c1deb (16632 in chips)\nSeat 2: Hero (15636 in chips)\n3a3c1deb: posts the ante 60\nHero: posts the ante 60\n3a3c1deb: posts small blind 250\nHero: posts big blind 500\n*** HOLE CARDS ***\nDealt to Hero [Kh 7h]\n3a3c1deb: raises 500 to 1000\nHero: calls 500\n*** FLOP *** [Jh Ts Th]\nHero: checks\n3a3c1deb: bets 945\nHero: calls 945\n*** SHOW DOWN ***\n3a3c1deb: shows [Tc Qh] (three of a kind, Tens)\nHero: shows [Kh 7h] (a pair of Tens)\n3a3c1deb collected 4010 from pot\n*** SUMMARY ***\nTotal pot 4010 | Rake 0\nBoard [Jh Ts Th]\nSeat 1: 3a3c1deb (button) (small blind) showed [Tc Qh] and won (4010)\nSeat 2: Hero (big blind) showed [Kh 7h] and lost";
        let (c1, q1) = crate::importer::process_hand_chunk(vec![hh_59294.into()], true, 1);
        let rc = db.ingest_hands("59294.txt", c1, q1).unwrap();
        let uid = rc.first_hand_uid.unwrap();
        let (h, _) = db.get_hand_summary_by_uid(uid).unwrap().unwrap();
        let hero_pid = db.resolve_player_id(pd_model::Room::PokerStars, "Hero").unwrap().unwrap();

        // Case 1: Poisoned row owned by villain `3a3c1deb` MUST be rejected for `Hero`.
        let mut cab_poison = HashMap::new();
        cab_poison.insert(h.dedup_key, vec!["3a3c1deb".to_string()]);
        let m_poison = VychitkaDbMatcher {
            local_uids_for_pid: HashMap::new(),
            local_uid_best_pid: HashMap::new(),
            cab_by_dedup: cab_poison,
            want_hero_nick: None,
        };
        assert!(
            !m_poison.matches_player_hand(&db, uid, h.dedup_key, hero_pid, Some("Hero"), true),
            "poisoned villain row '3a3c1deb' must NOT match Hero"
        );

        // Case 2: Legitimate cross-DB alias `GarryKane` (not seated at table) MUST match `Hero`.
        let mut cab_alias = HashMap::new();
        cab_alias.insert(h.dedup_key, vec!["GarryKane".to_string()]);
        let m_alias = VychitkaDbMatcher {
            local_uids_for_pid: HashMap::new(),
            local_uid_best_pid: HashMap::new(),
            cab_by_dedup: cab_alias,
            want_hero_nick: None,
        };
        assert!(
            m_alias.matches_player_hand(&db, uid, h.dedup_key, hero_pid, Some("Hero"), true),
            "cross-DB alias 'GarryKane' (not seated at table) MUST match Hero"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p0_08_export_respects_decision_stack_filter_and_p1_03_capped_export_stops_early() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5100_export_plan_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = crate::state::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("cfg.sqlite")).unwrap();
        let db_path = dir.join("test.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();

        let mk_hh = |id: u64, eff_chips: u64| {
            format!(
                "PokerStars Hand #{id}: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 10:00:{id:02} UTC\n\
                 Table 'T1' 6-max Seat #1 is the button\n\
                 Seat 1: Hero (${eff_chips}.00 in chips)\n\
                 Seat 2: Villain ($100.00 in chips)\n\
                 Hero: posts small blind $0.50\n\
                 Villain: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to Hero [As Ks]\n\
                 Hero: raises $1.50 to $2.00\n\
                 Villain: folds\n\
                 Uncalled bet ($1.00) returned to Hero\n\
                 Hero collected $2.00 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $2.00 | Rake $0\n"
            )
        };
        let (canonical, q) = crate::importer::process_hand_chunk(
            vec![mk_hh(1, 8), mk_hh(2, 50), mk_hh(3, 6)],
            true,
            1,
        );
        assert!(q.is_empty());
        {
            let mut db = db_arc.write().unwrap();
            db.ingest_hands("exp.txt", canonical, vec![]).unwrap();
        }

        let hero_id = {
            let db = db_arc.read().unwrap();
            db.resolve_player_id(pd_model::Room::PokerStars, "Hero").unwrap().unwrap()
        };
        let stack_filter = FilterSpec {
            stack_filters: vec![crate::dto::StackFilterDto {
                basis: "eff_stack_at_decision".into(),
                min_bb: None,
                max_bb: Some(10.0),
                max_exclusive: false,
            }],
            ..Default::default()
        };

        // P0-08: Both Player subject and AllPlayers honor `eff_at_decision <= 10 bb` -> 2 of 3 hands
        for subj in [
            Some(SubjectSpec::Player { player_id: hero_id }),
            Some(SubjectSpec::All),
        ] {
            let req = ExportHandsFilterRequest {
                source_mode: Some("db".into()),
                subject: subj,
                filter: Some(stack_filter.clone()),
                ..Default::default()
            };
            let preview = build_export_plan(&state, &req, ExportPlanLimit::CountOnly).unwrap();
            assert_eq!(preview.len(), 2, "P0-08 decision-stack filter must yield 2 hands");
        }

        // P1-03: Capped limit stops cleanly at cap (1)
        let req_all = ExportHandsFilterRequest {
            source_mode: Some("db".into()),
            subject: Some(SubjectSpec::Player { player_id: hero_id }),
            ..Default::default()
        };
        let capped = build_export_plan(&state, &req_all, ExportPlanLimit::Capped(1)).unwrap();
        assert_eq!(capped.len(), 1);

        // R5-B2-PREVIEW parity: cross-room mismatch in `All` & `Player` fails BOTH preview & download identically
        fn copy_dir_recursive(src: &Path, dst: &Path) {
            std::fs::create_dir_all(dst).unwrap();
            for entry in std::fs::read_dir(src).unwrap().flatten() {
                let sp = entry.path();
                let dp = dst.join(entry.file_name());
                if sp.is_dir() {
                    copy_dir_recursive(&sp, &dp);
                } else {
                    std::fs::copy(&sp, &dp).unwrap();
                }
            }
        }
        drop(db_arc);
        let bad_db_path = dir.join("test_bad.pddb");
        copy_dir_recursive(&db_path, &bad_db_path);
        let mut seg_dir_opt = None;
        for entry in std::fs::read_dir(bad_db_path.join("segments")).unwrap().flatten() {
            if entry.path().join("hands.bin").is_file() {
                seg_dir_opt = Some(entry.path());
                break;
            }
        }
        let seg_dir = seg_dir_opt.expect("segment dir");
        let mut hands_bytes = std::fs::read(seg_dir.join("hands.bin")).unwrap();
        let rec_sz = std::mem::size_of::<pd_model::HandRec>();
        assert!(hands_bytes.len() >= rec_sz);
        unsafe {
            let mut rec0: pd_model::HandRec = std::ptr::read_unaligned(hands_bytes.as_ptr().cast());
            rec0.room_id = pd_model::Room::GGPoker as u8;
            std::ptr::write_unaligned(hands_bytes.as_mut_ptr().cast(), rec0);
        }
        std::fs::write(seg_dir.join("hands.bin"), hands_bytes).unwrap();
        state.set_active_db(&bad_db_path).unwrap();
        for subj in [
            Some(SubjectSpec::Player { player_id: hero_id }),
            Some(SubjectSpec::All),
        ] {
            let req_p = ExportHandsFilterRequest {
                source_mode: Some("db".into()),
                subject: subj.clone(),
                ..Default::default()
            };
            assert!(
                build_export_plan(&state, &req_p, ExportPlanLimit::CountOnly).is_err(),
                "R5-B2-PREVIEW: preview must reject cross-room hand instead of returning 3 while download 500s (subj={subj:?})"
            );
            assert!(
                build_export_plan(&state, &req_p, ExportPlanLimit::Full).is_err(),
                "R5-B2-PREVIEW: full download plan must also reject cross-room hand (subj={subj:?})"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5100_wave5b_export_room2049_dupe_and_base513_gap_legacy_fail_closed() {
        let dir = std::env::temp_dir().join(format!(
            "pd_v5100_exp_b2_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mk_hu = |id: u64, seat3: Option<&str>| {
            let s3_h = seat3
                .map(|n| format!("Seat 3: {n} ($100.00 in chips)\n"))
                .unwrap_or_default();
            let s3_f = seat3
                .map(|n| format!("{n}: folds\n"))
                .unwrap_or_default();
            format!(
                "PokerStars Hand #{}: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 11:{:02}:{:02} UTC\n\
                 Table 'E{id}' 6-max Seat #1 is the button\n\
                 Seat 1: Alpha ($100.00 in chips)\n\
                 Seat 2: Bravo ($100.00 in chips)\n\
                 {s3_h}\
                 Alpha: posts small blind $0.50\n\
                 Bravo: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to Alpha [As Ks]\n\
                 {s3_f}Alpha: raises $1.50 to $2.00\n\
                 Bravo: folds\n\
                 Uncalled bet ($1.00) returned to Alpha\n\
                 Alpha collected $2.00 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $2.00 | Rake $0\n",
                900_000 + id,
                (id / 60) % 60,
                id % 60
            )
        };

        // 1. `room2049-dupe`: All-players export >2048 fast path rejects duplicate seat_no on BOTH preview and download
        let cfg = crate::state::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("cfg.sqlite")).unwrap();
        let close_all_dbs = || {
            let mut mgr = state.db_mgr.write().unwrap();
            mgr.active_path = None;
            mgr.databases.clear();
        };
        let db2049_path = dir.join("room2049_dupe.pddb");
        {
            let (_p, db_arc) = state.open_or_create_db(&db2049_path, true, true).unwrap();
            let raws: Vec<String> = (1..=2049).map(|i| mk_hu(i, None)).collect();
            let (canon, q) = crate::importer::process_hand_chunk(raws, true, 1);
            assert!(q.is_empty());
            db_arc.write().unwrap().ingest_hands("h2049.txt", canon, vec![]).unwrap();
        }
        close_all_dbs();

        let seg_dir = std::fs::read_dir(db2049_path.join("segments"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.join("hands.bin").is_file())
            .unwrap();
        {
            let mut recs = {
                let seg = pd_storage::SegmentReader::open(&seg_dir).unwrap();
                seg.read_all_player_hands_ephemeral().unwrap()
            };
            let s1_p = recs.iter().find(|r| r.hand_local_idx == 0).unwrap().seat_no;
            let idx_second = recs
                .iter()
                .position(|r| r.hand_local_idx == 0 && r.seat_no != s1_p)
                .unwrap();
            recs[idx_second].seat_no = s1_p;
            let mut zst_out = Vec::new();
            let mut blks = Vec::new();
            let mut off = 0u64;
            for (bi, ch) in recs.chunks(pd_storage::PLAYER_BLOCK_RECS).enumerate() {
                let comp = pd_storage::segment::compress_block(bytemuck::cast_slice(ch), 1).unwrap();
                blks.push(pd_storage::segment::PlayerBlockEntry {
                    first_rec_idx: (bi * pd_storage::PLAYER_BLOCK_RECS) as u64,
                    rec_count: ch.len() as u32,
                    compressed_len: comp.len() as u32,
                    block_offset: off,
                });
                off += comp.len() as u64;
                zst_out.extend_from_slice(&comp);
            }
            std::fs::write(seg_dir.join("player_hands.zst"), &zst_out).unwrap();
            std::fs::write(seg_dir.join("player_blocks.idx"), bytemuck::cast_slice(&blks)).unwrap();
        }
        state.set_active_db(&db2049_path).unwrap();
        let req_all = ExportHandsFilterRequest {
            source_mode: Some("db".into()),
            subject: Some(SubjectSpec::All),
            ..Default::default()
        };
        assert!(build_export_plan(&state, &req_all, ExportPlanLimit::CountOnly).is_err());
        assert!(build_export_plan(&state, &req_all, ExportPlanLimit::Full).is_err());
        close_all_dbs();

        // 2. `base513-gap-L1H1`: Apreview/Adownload, Ppreview/Pdownload, and Upreview/Udownload all fail closed
        let db513_path = dir.join("base513_gap.pddb");
        let (bravo_pid, charlie_pid) = {
            let (_p, db_arc) = state.open_or_create_db(&db513_path, true, true).unwrap();
            let (c1, q1) = crate::importer::process_hand_chunk(vec![mk_hu(1, Some("CharlieGap"))], true, 1);
            assert!(q1.is_empty());
            let (c2, q2) = crate::importer::process_hand_chunk(
                (2..=514u64)
                    .map(|i| {
                        let s3 = if i <= 4 {
                            "Delta".to_string()
                        } else {
                            format!("O{i}")
                        };
                        mk_hu(i, Some(&s3))
                    })
                    .collect(),
                true,
                2,
            );
            assert!(q2.is_empty());
            let mut db = db_arc.write().unwrap();
            db.ingest_hands("s1.txt", c1, vec![]).unwrap();
            db.ingest_hands("s2.txt", c2, vec![]).unwrap();
            (
                db.resolve_player_id(pd_model::Room::PokerStars, "Bravo").unwrap().unwrap(),
                db.resolve_player_id(pd_model::Room::PokerStars, "CharlieGap").unwrap().unwrap(),
            )
        };
        close_all_dbs();
        let mut sdirs: Vec<_> = std::fs::read_dir(db513_path.join("segments"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("hands.bin").is_file())
            .collect();
        sdirs.sort();
        assert_eq!(sdirs.len(), 2);
        let s2_dir = &sdirs[1];
        let mut csr_b = std::fs::read(s2_dir.join("player_csr.idx")).unwrap();
        let entries: &mut [pd_model::PlayerCsrEntry] = bytemuck::cast_slice_mut(&mut csr_b);
        assert_eq!(entries.len(), 513);
        let b_idx = entries.iter().position(|e| e.player_id == bravo_pid).unwrap();
        entries[b_idx].player_id = charlie_pid;
        std::fs::write(s2_dir.join("player_csr.idx"), &csr_b).unwrap();
        std::fs::remove_file(s2_dir.join("csr_integrity.bin")).unwrap();

        // Deep absent-PID CSR bracket tampering belongs in `verify_restore_integrity()` so fast export queries skip Bloom misses.
        assert!(!pd_storage::Database::open_read_only(&db513_path)
            .unwrap()
            .verify_restore_integrity()
            .unwrap()
            .ok);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r4_p1_10_export_and_graph_hand_flags_overlay_parity() {
        use crate::handlers_players::compute_player_graph_sync_with_threshold;
        use pd_model::{
            canonicalize_and_verify, hand_flags, ActionKind, BoardSet, Currency, GameFormat,
            GameType, HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
        };

        let make_overlay_ev_hand = |p2_cards: &str| {
            let bb = UNIT_SCALE;
            let mut boards = BoardSet::EMPTY;
            let bc: Vec<_> = ["As", "7d", "2c", "Ks", "9h"]
                .into_iter()
                .map(|s| pd_model::Card::parse(s).unwrap())
                .collect();
            boards.set_board(0, &bc);
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: "909001".to_string(),
                tournament_id: None,
                table_name: "ExpOv".to_string(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_765_200_100,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 0,
                bounty_pool_cents: 0,
                buyin_currency: Currency::Usd,
                buyin_known: false,
                tournament_level: 0,
                rake_units: 0,
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: Some(40 * bb),
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: "HeroExp".to_string(),
                        starting_stack: 20 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("Ah Ad"),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: true,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: "VilExp".to_string(),
                        starting_stack: 20 * bb,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens(p2_cards),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: !p2_cards.is_empty(),
                        mucked_hand: false,
                    },
                ],
                events: vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Turn, ActionKind::Bet, 19 * bb),
                    RawEvent::simple(1, Street::Turn, ActionKind::Call, 19 * bb),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 40 * bb),
                ],
                boards,
                raw_text: format!("ExpOv:{p2_cards}"),
            };
            let mut ch = canonicalize_and_verify(raw, 1, 1).unwrap();
            pd_equity::classify::enrich_hand(&mut ch);
            let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
            ch
        };

        let dir = std::env::temp_dir().join(format!(
            "pd_srv_r4_exp_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::state::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            initial_db: None,
            ui_dist_dir: None,
            ..Default::default()
        };
        let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
        let db_path = dir.join("exp.pddb");
        let (_p, db_arc) = state.open_or_create_db(&db_path, true, true).unwrap();
        let hero_pid = {
            let mut db = db_arc.write().unwrap();
            db.ingest_hands("h.txt", vec![make_overlay_ev_hand("")], vec![])
                .unwrap();
            db.ingest_hands("r.txt", vec![make_overlay_ev_hand("Kh Kd")], vec![])
                .unwrap();
            db.resolve_player_id(Room::PokerStars, "HeroExp")
                .unwrap()
                .unwrap()
        };

        let mut qf = pd_stats::QueryFilter::new();
        qf.hand_flags_all = hand_flags::HAS_ALLIN_EQUITY;

        let req_all = ExportHandsFilterRequest {
            subject: Some(SubjectSpec::All),
            ..Default::default()
        };
        match build_export_plan_with_qf(&state, &req_all, qf.clone(), ExportPlanLimit::Full, &|| false).unwrap() {
            ExportPlan::Db { items, .. } => {
                assert_eq!(items.len(), 1, "export AllPlayers + HAS_ALLIN_EQUITY must match overlaid hand");
            }
            _ => panic!("expected Db plan"),
        }

        let req_pl = ExportHandsFilterRequest {
            subject: Some(SubjectSpec::Player { player_id: hero_pid }),
            ..Default::default()
        };
        match build_export_plan_with_qf(&state, &req_pl, qf.clone(), ExportPlanLimit::Full, &|| false).unwrap() {
            ExportPlan::Db { items, .. } => {
                assert_eq!(items.len(), 1, "export Player + HAS_ALLIN_EQUITY must match overlaid hand");
            }
            _ => panic!("expected Db plan"),
        }

        let req_uids = ExportHandsFilterRequest {
            source_mode: Some("hand_uids".to_string()),
            hand_uids: Some(vec![1]),
            subject: Some(SubjectSpec::Player { player_id: hero_pid }),
            ..Default::default()
        };
        match build_export_plan_with_qf(&state, &req_uids, qf.clone(), ExportPlanLimit::Full, &|| false).unwrap() {
            ExportPlan::Db { items, .. } => {
                assert_eq!(items.len(), 1, "export HandUids + HAS_ALLIN_EQUITY must match overlaid hand");
            }
            _ => panic!("expected Db plan"),
        }

        {
            let db = db_arc.read().unwrap();
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let t0 = std::time::Instant::now();
            let gr_single = compute_player_graph_sync_with_threshold(
                &db,
                pd_stats::Subject::player(hero_pid),
                "HeroExp".into(),
                "player".into(),
                &qf,
                100,
                &cancel,
                1000,
                t0,
            )
            .unwrap();
            assert_eq!(gr_single.total_hands, 1);
            assert!(
                (gr_single.ev_bb.unwrap() - 19.0909).abs() < 0.02,
                "single-player graph filtered by HAS_ALLIN_EQUITY must return overlaid ~19.0909 bb, got {:?}",
                gr_single.ev_bb
            );

            let gr_pool = compute_player_graph_sync_with_threshold(
                &db,
                pd_stats::Subject::AllPlayers,
                "All".into(),
                "all".into(),
                &qf,
                100,
                &cancel,
                1000,
                t0,
            )
            .unwrap();
            assert_eq!(gr_pool.total_hands, 1);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
