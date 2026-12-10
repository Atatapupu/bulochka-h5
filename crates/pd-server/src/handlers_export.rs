//! Streaming filtered hand history export (`.txt` / `.zip` by day or 10k-hand chunks,
//! scoped by Player / Alias / Cohort / Room / All, dates, buy-ins, formats, spot UIDs,
//! and Bulochka Vychitka error zones).

use crate::dto::{
    build_query_filter, resolve_subject_global, strip_nul, strip_windows_unc_prefix_str, FilterSpec,
    SubjectSpec,
};
use crate::error::{ApiError, ApiResult};
use crate::handlers_bulochka::{
    bulochka_nick_matches_strict, bulochka_nick_matches_strict_excluding,
    cabinet_scope_key_from_state, candidate_dedup_keys_for_remote_hand, collect_other_seat_nicks,
    parse_remote_room,
};
use crate::handlers_hands::{
    build_export_hh_with_options, format_raw_hh_with_options, ExportHhOptions,
};
use crate::state::{AppState, ExportJobHandle, ExportJobStatusDto};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use pd_model::{pf_flags, Room};
use pd_stats::query::{CompiledFilter, QueryFilter};
use pd_storage::{BulochkaCabinetMistakeRecord, Database};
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
    /// `"db"` (default), `"cabinet"`, or `"hand_uids"`.
    #[serde(default)]
    pub source_mode: Option<String>,
    #[serde(default)]
    pub subject: Option<SubjectSpec>,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub hand_uids: Option<Vec<u64>>,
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
}

impl ExportSourceMode {
    fn parse(raw: Option<&str>) -> ApiResult<Self> {
        match raw.map(str::trim).unwrap_or("") {
            "" | "db" => Ok(Self::Db),
            "cabinet" => Ok(Self::Cabinet),
            "hand_uids" | "uids" | "spot" => Ok(Self::HandUids),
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

#[derive(Clone)]
struct DbMatchItem {
    hand_uid: u64,
    target_player_id: Option<u64>,
    timestamp_utc: i64,
}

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
        db_path: PathBuf,
        db_arc: Arc<std::sync::RwLock<Database>>,
    },
    Cabinet {
        items: Vec<CabinetMatchItem>,
        subject_label: String,
        has_vychitka_evals: bool,
    },
}

impl ExportPlan {
    fn len(&self) -> u64 {
        match self {
            Self::Db { items, .. } => items.len() as u64,
            Self::Cabinet { items, .. } => items.len() as u64,
        }
    }

    fn db_path(&self) -> Option<&PathBuf> {
        match self {
            Self::Db { db_path, .. } => Some(db_path),
            Self::Cabinet { .. } => None,
        }
    }

    fn preview_dto(&self, browser_limit: usize) -> ExportHandsPreviewResponse {
        let matched = self.len();
        let (subject_label, source_mode, has_vychitka_evals) = match self {
            Self::Db {
                subject_label,
                source_mode,
                has_vychitka_evals,
                ..
            } => (
                subject_label.clone(),
                source_mode.as_str().to_string(),
                *has_vychitka_evals,
            ),
            Self::Cabinet {
                subject_label,
                has_vychitka_evals,
                ..
            } => (
                subject_label.clone(),
                ExportSourceMode::Cabinet.as_str().to_string(),
                *has_vychitka_evals,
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

struct VychitkaDbMatcher {
    local_uids_for_pid: HashMap<u64, HashSet<u64>>,
    local_uid_best_pid: HashMap<u64, u64>,
    cab_by_dedup: HashMap<u64, Vec<String>>,
    want_hero_nick: Option<String>,
}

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
        hand_uid: u64,
        dedup_key: u64,
        cf: &CompiledFilter,
        hand: &pd_model::HandRec,
        players: &[pd_model::PlayerHandRec],
    ) -> Option<u64> {
        if let Some(&pid) = self.local_uid_best_pid.get(&hand_uid) {
            if let Some(p) = players.iter().find(|r| r.player_id == pid) {
                if !cf.has_player_level_filters() || cf.matches_hand(hand, p) {
                    return Some(pid);
                }
            } else if !cf.has_player_level_filters() {
                return Some(pid);
            }
        }
        if dedup_key != 0 {
            if let Some(nicks) = self.cab_by_dedup.get(&dedup_key) {
                for p in players {
                    if cf.has_player_level_filters() && !cf.matches_hand(hand, p) {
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
                        return Some(p.player_id);
                    }
                }
            }
        }
        None
    }
}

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

fn build_export_plan(state: &AppState, req: &ExportHandsFilterRequest) -> ApiResult<ExportPlan> {
    let mode = ExportSourceMode::parse(req.source_mode.as_deref())?;
    let qf = build_query_filter(req.filter.as_ref())?;

    if mode == ExportSourceMode::Cabinet {
        let scope_key = cabinet_scope_key_from_state(state, req.vychitka_player.as_deref())?;
        let Some(scope) = scope_key else {
            return Ok(ExportPlan::Cabinet {
                items: Vec::new(),
                subject_label: "Вычитка · Кабинет".to_string(),
                has_vychitka_evals: false,
            });
        };
        let zone = normalize_zone_param(req.vychitka_zone.as_deref()).unwrap_or("20");
        let rooms_filter = qf.rooms.clone();
        let store = state
            .bulochka_cabinet
            .lock()
            .map_err(|_| ApiError::internal("cabinet store lock poisoned"))?;
        let mut items = Vec::new();
        let mut offset = 0usize;
        const PAGE: usize = 10_000;
        let mut any_total = 0u64;
        loop {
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
            offset += got;
            if got == 0 || (offset as u64) >= total {
                break;
            }
        }
        items.sort_by(|a, b| {
            a.timestamp_utc
                .cmp(&b.timestamp_utc)
                .then_with(|| a.remote_hand_id.cmp(&b.remote_hand_id))
        });
        let label = match req.vychitka_hero_nick.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(nick) => format!("Вычитка · Кабинет ({nick})"),
            None => "Вычитка · Кабинет".to_string(),
        };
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
        let target_pids: Option<HashSet<u64>> = subject
            .explicit_members()
            .map(|m| m.into_iter().map(|x| x.player_id).collect());
        let cf = qf.compile(&subject);
        let tombstoned = db.tombstoned_uploads();
        let overlays = db.card_overlay_view();
        let mut seen = HashSet::with_capacity(req_uids.len());
        let mut items = Vec::with_capacity(req_uids.len());
        for &uid in req_uids {
            if uid == 0 || !seen.insert(uid) {
                continue;
            }
            let Some((seg, local_idx, hand)) = find_live_hand_header(&db, tombstoned, uid) else {
                continue;
            };
            if !cf.matches_hand_header(&hand) {
                continue;
            }
            let mut target_pid = None;
            if target_pids.is_some() || cf.has_player_level_filters() {
                let mut players = seg.hand_players_ephemeral(local_idx);
                for p in &mut players {
                    overlays.apply(p);
                }
                let matched = players.iter().find(|p| {
                    target_pids
                        .as_ref()
                        .is_none_or(|set| set.contains(&p.player_id))
                        && cf.matches_hand(&hand, p)
                });
                let Some(p) = matched else {
                    continue;
                };
                target_pid = Some(p.player_id);
            }
            items.push(DbMatchItem {
                hand_uid: uid,
                target_player_id: target_pid,
                timestamp_utc: hand.timestamp_utc,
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
            db_path,
            db_arc: db_arc_for_plan,
        });
    }

    // ExportSourceMode::Db
    let cf = qf.compile(&subject);
    if cf.impossible {
        return Ok(ExportPlan::Db {
            items: Vec::new(),
            subject_label,
            source_mode: mode,
            has_vychitka_evals,
            db_path,
            db_arc: db_arc_for_plan,
        });
    }

    let zone_opt = normalize_zone_param(req.vychitka_zone.as_deref());
    let members = subject.explicit_members();
    let vychitka_matcher = if let Some(zone) = zone_opt {
        let hero_pids: Option<Vec<u64>> = members
            .as_ref()
            .map(|ms| ms.iter().map(|m| m.player_id).collect());
        let matcher = build_vychitka_db_matcher(state, &db, hero_pids.as_deref(), req, zone)?;
        if matcher.is_empty_eval_store() {
            return Ok(ExportPlan::Db {
                items: Vec::new(),
                subject_label,
                source_mode: mode,
                has_vychitka_evals,
                db_path,
                db_arc: db_arc_for_plan,
            });
        }
        Some(matcher)
    } else {
        None
    };

    let mut seen_uids: HashSet<u64> = HashSet::new();
    let mut items: Vec<DbMatchItem> = Vec::new();
    let tombstoned = db.tombstoned_uploads();
    let overlays = db.card_overlay_view();

    if let Some(member_list) = members {
        let member_names: Vec<(&pd_stats::AliasMember, Option<String>)> = member_list
            .iter()
            .map(|m| {
                let pname = db.player_name_owned(m.player_id).map(|(_, n)| n);
                (m, pname)
            })
            .collect();
        let has_tombstones = !tombstoned.is_empty();
        for seg in db.segments() {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                continue;
            }
            if !cf.segment_may_match(hdr) {
                continue;
            }
            let hands = seg.hands();
            for (m, player_name) in &member_names {
                seg.for_each_player_hand_rec(m.player_id, |raw_rec| {
                    if has_tombstones && tombstoned.contains(&raw_rec.upload_id) {
                        return;
                    }
                    let Some(hand) = hands.get(raw_rec.hand_local_idx as usize) else {
                        return;
                    };
                    if !m.matches_timestamp(hand.timestamp_utc) {
                        return;
                    }
                    if !cf.matches_hand_non_card(hand, &raw_rec) {
                        return;
                    }
                    let mut rec = raw_rec;
                    if cf.only_with_hole_cards && rec.hole_len == 0 {
                        overlays.apply(&mut rec);
                        if rec.hole_len == 0 {
                            return;
                        }
                    }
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
                            return;
                        }
                    }
                    if seen_uids.insert(hand.hand_uid) {
                        items.push(DbMatchItem {
                            hand_uid: hand.hand_uid,
                            target_player_id: Some(m.player_id),
                            timestamp_utc: hand.timestamp_utc,
                        });
                    }
                });
            }
        }
    } else {
        let has_tombstones = !tombstoned.is_empty();
        let need_players = cf.has_player_level_filters() || vychitka_matcher.is_some();
        for seg in db.segments() {
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                continue;
            }
            if !cf.segment_may_match(hdr) {
                continue;
            }
            for (idx, hand) in seg.hands().iter().enumerate() {
                if has_tombstones && tombstoned.contains(&hand.upload_id) {
                    continue;
                }
                if !cf.matches_hand_header(hand) {
                    continue;
                }
                let target_pid = if need_players {
                    let mut players = seg.hand_players_ephemeral(idx as u32);
                    for p in &mut players {
                        overlays.apply(p);
                    }
                    if let Some(ref vm) = vychitka_matcher {
                        let Some(pid) = vm.find_matching_seat_for_hand(
                            &db,
                            hand.hand_uid,
                            hand.dedup_key,
                            &cf,
                            hand,
                            &players,
                        ) else {
                            continue;
                        };
                        Some(pid)
                    } else {
                        let Some(p) = players.iter().find(|p| cf.matches_hand(hand, p)) else {
                            continue;
                        };
                        Some(p.player_id)
                    }
                } else {
                    None
                };
                if seen_uids.insert(hand.hand_uid) {
                    items.push(DbMatchItem {
                        hand_uid: hand.hand_uid,
                        target_player_id: target_pid,
                        timestamp_utc: hand.timestamp_utc,
                    });
                }
            }
        }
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
            // Batch read lock in chunks of 256 hands so UI readers are never blocked for long.
            let mut pos = 0usize;
            while pos < items.len() {
                if is_cancelled() {
                    return Err("CANCELLED".to_string());
                }
                let end = (pos + 256).min(items.len());
                let db = db_arc
                    .read()
                    .map_err(|_| "db lock poisoned".to_string())?;
                for item in &items[pos..end] {
                    let stored_opt = db
                        .get_hand_by_uid(item.hand_uid)
                        .map_err(|e| e.to_string())?;
                    let Some(stored) = stored_opt else {
                        stats.skipped += 1;
                        continue;
                    };
                    let hh =
                        build_export_hh_with_options(&db, &stored, item.target_player_id, hh_opts);
                    let trimmed = hh.trim();
                    if trimmed.is_empty() {
                        stats.skipped += 1;
                    } else {
                        write_hand_text(item.timestamp_utc, trimmed, &mut stats)?;
                    }
                }
                drop(db);
                pos = end;
                on_progress(&stats);
            }
        }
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

fn validate_export_output_path(raw: &str) -> ApiResult<(PathBuf, PathBuf, File, String)> {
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

fn finalize_atomic_export_file(tmp_path: &Path, target: &Path) -> Result<u64, String> {
    let bytes = std::fs::metadata(tmp_path).map(|m| m.len()).unwrap_or(0);
    #[cfg(windows)]
    if target.exists() {
        std::fs::remove_file(target)
            .map_err(|e| format!("не удалось перезаписать '{}': {e}", target.display()))?;
    }
    std::fs::rename(tmp_path, target).map_err(|e| {
        let _ = std::fs::remove_file(tmp_path);
        format!(
            "не удалось сохранить итог в '{}': {e}",
            target.display()
        )
    })?;
    Ok(bytes)
}

pub async fn preview_hands_export(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ExportHandsFilterRequest>,
) -> ApiResult<Json<ExportHandsPreviewResponse>> {
    let _ = ExportOutputMode::parse(req.output_mode.as_deref())?;
    let _ = parse_export_format(req.format.as_deref())?;
    let state_cl = Arc::clone(&state);
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<ExportHandsPreviewResponse> {
        let plan = build_export_plan(&state_cl, &req)?;
        Ok(plan.preview_dto(MAX_BROWSER_DOWNLOAD_HANDS))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(resp))
}

pub async fn start_hands_export(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ExportHandsStartRequest>,
) -> ApiResult<Json<ExportJobStatusDto>> {
    let output_mode = ExportOutputMode::parse(req.query.output_mode.as_deref())?;
    let force_ps = parse_export_format(req.query.format.as_deref())?;
    let chunk_size = req.query.chunk_size.unwrap_or(10_000).clamp(100, 100_000);
    let hh_opts = ExportHhOptions {
        force_ps_format: force_ps || req.query.anonymize,
        anonymize: req.query.anonymize,
    };

    let (target_path, tmp_path, tmp_file, clean_target_str) =
        validate_export_output_path(&req.output_path)?;

    let state_plan = Arc::clone(&state);
    let query_cl = req.query.clone();
    let plan = match tokio::task::spawn_blocking(move || build_export_plan(&state_plan, &query_cl))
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
    let job_bg = Arc::clone(&job);
    let state_bg = Arc::clone(&state);

    tokio::task::spawn_blocking(move || {
        job_bg.update(|s| s.phase = "writing".to_string());
        let is_cancelled = || job_bg.is_cancelled();
        let res = stream_write_export(
            tmp_file,
            &state_bg,
            &plan,
            hh_opts,
            output_mode,
            chunk_size,
            &is_cancelled,
            |st| {
                job_bg.update(|s| {
                    s.exported = st.exported;
                    s.skipped = st.skipped;
                    s.bytes_written = st.bytes_written;
                    s.files_written = st.files_written;
                });
            },
        );

        match res {
            Ok(st) => {
                if job_bg.is_cancelled() {
                    let _ = std::fs::remove_file(&tmp_path);
                    mark_export_cancelled(&job_bg);
                    return;
                }
                job_bg.update(|s| s.phase = "finalizing".to_string());
                match finalize_atomic_export_file(&tmp_path, &target_path) {
                    Ok(actual_bytes) => {
                        let elapsed = job_bg.started_at.elapsed().as_secs_f64();
                        job_bg.update(|s| {
                            s.status = "done".to_string();
                            s.phase = "done".to_string();
                            s.exported = st.exported;
                            s.skipped = st.skipped;
                            s.bytes_written = actual_bytes.max(st.bytes_written);
                            s.files_written = st.files_written;
                            s.elapsed_sec = elapsed;
                        });
                    }
                    Err(msg) => mark_export_error(&job_bg, msg),
                }
            }
            Err(msg) if msg == "CANCELLED" => {
                let _ = std::fs::remove_file(&tmp_path);
                mark_export_cancelled(&job_bg);
            }
            Err(msg) => {
                let _ = std::fs::remove_file(&tmp_path);
                mark_export_error(&job_bg, msg);
            }
        }
    });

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

    let state_cl = Arc::clone(&state);
    let (bytes, is_zip) = tokio::task::spawn_blocking(move || -> ApiResult<(Vec<u8>, bool)> {
        let plan = build_export_plan(&state_cl, &req)?;
        let n = plan.len();
        if n == 0 {
            return Err(ApiError::bad_request(
                "нет раздач, подходящих под выбранные фильтры",
            ));
        }
        if n > MAX_BROWSER_DOWNLOAD_HANDS as u64 {
            return Err(ApiError::bad_request(format!(
                "слишком много раздач для браузерного скачивания: {n} (лимит {MAX_BROWSER_DOWNLOAD_HANDS}). Сузьте фильтры или используйте десктопное приложение."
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
            &|| false,
            |_| {},
        )
        .map_err(ApiError::internal)?;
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
}
