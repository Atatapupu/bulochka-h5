use crate::dto::{build_query_filter, resolve_subject_global, FilterSpec, SubjectSpec};
use crate::error::{ApiError, ApiResult};
use crate::handlers_stats::{looks_like_h2n_stat_id, resolve_stat_id_in_registry};
use crate::state::{AppState, CachedPopup, CancelOnDrop};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use pd_antifraud::{
    build_spin_analytics_report_cancellable, build_subjects_compare_cancellable,
    CompareStatRowSpec, CompareSubjectSpec, SpinAnalyticsReport, SubjectsComparePayload,
    SubjectsCompareSpec,
};
use pd_stats::{
    compute_pot_report_with_index_cancellable, pot_report_to_dashboard_json,
    query_cached_pot_hand_uids, query_cached_pot_hands, query_pot_report_hand_uids_cancellable,
    query_pot_report_hands_cancellable, FlopPlayersFilter, HandStrengthStreet, NetThresholdScope,
    PotBucketDrill, PotHandsPageResult, PotHandsSort, PotReportResult, PotReportSections,
    PotReportSpec, PotReportStackBasis, PotTypeFilter, StasFilterTag, StatRegistry,
    TriFilter,
};
use pd_storage::{normalize_folder_path, GlobalConfigStore, ResearchRunRecord, ScriptPresetRecord};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_EMBEDDED_SCRIPT_BYTES: usize = 512 * 1024;
const MAX_RESEARCH_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;

#[derive(Deserialize)]
pub struct ListResearchQuery {
    pub kind: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

fn extract_snapshot_sig(params: &serde_json::Value) -> Option<String> {
    params
        .get("db_snapshot_sig")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn ensure_expected_db_uuid(actual_uuid: &str, expected: Option<&str>) -> ApiResult<()> {
    if let Some(exp) = expected.map(str::trim).filter(|s| !s.is_empty()) {
        if exp != actual_uuid {
            return Err(ApiError::conflict(format!(
                "активная база изменилась после расчёта (ожидалась db_uuid={exp}, текущая={actual_uuid})"
            )));
        }
    }
    Ok(())
}

#[derive(Deserialize, Default)]
pub struct ExpectedDbUuidQuery {
    #[serde(default)]
    pub expected_db_uuid: Option<String>,
}

fn validate_kind_slug(kind: &str) -> bool {
    !kind.is_empty()
        && kind.len() <= 64
        && kind
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn extract_db_uuid(params: &serde_json::Value) -> Option<String> {
    params
        .get("db_uuid")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_db_snapshot_sig(params: &serde_json::Value) -> Option<String> {
    params
        .get("db_snapshot_sig")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn compute_run_is_stale(
    run_uuid: Option<&str>,
    current_uuid: &str,
    run_sig: Option<&str>,
    current_sig: &str,
) -> bool {
    let uuid_mismatch = run_uuid
        .is_some_and(|u| !u.is_empty() && !current_uuid.is_empty() && u != current_uuid);
    let sig_mismatch = run_sig
        .is_some_and(|s| !s.is_empty() && !current_sig.is_empty() && s != current_sig);
    uuid_mismatch || sig_mismatch
}

#[derive(Clone, Debug, Serialize)]
pub struct ResearchRunSummaryDto {
    pub run_id: i64,
    pub title: String,
    pub kind: String,
    pub script_path: String,
    pub script_hash: String,
    pub params: serde_json::Value,
    pub folder: String,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_db_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_snapshot_sig: Option<String>,
    #[serde(default)]
    pub is_stale: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ResearchRunDetailDto {
    pub run_id: i64,
    pub title: String,
    pub kind: String,
    pub script_path: String,
    pub script_hash: String,
    pub params: serde_json::Value,
    pub payload: serde_json::Value,
    pub folder: String,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_db_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_snapshot_sig: Option<String>,
    pub current_db_snapshot_sig: String,
    pub is_stale: bool,
}

fn to_summary(
    rec: ResearchRunRecord,
    current_uuid: &str,
    current_sig: &str,
) -> ResearchRunSummaryDto {
    let params = serde_json::from_str(&rec.params_json).unwrap_or_else(|_| serde_json::json!({}));
    let db_uuid = extract_db_uuid(&params);
    let db_snapshot_sig = extract_snapshot_sig(&params);
    let is_stale = compute_run_is_stale(
        db_uuid.as_deref(),
        current_uuid,
        db_snapshot_sig.as_deref(),
        current_sig,
    );
    ResearchRunSummaryDto {
        run_id: rec.run_id,
        title: rec.title,
        kind: rec.kind,
        script_path: rec.script_path,
        script_hash: rec.script_hash,
        params,
        folder: rec.folder,
        created_at: rec.created_at,
        db_uuid,
        current_db_uuid: (!current_uuid.is_empty()).then(|| current_uuid.to_string()),
        db_snapshot_sig,
        is_stale,
    }
}

fn to_detail(
    rec: ResearchRunRecord,
    current_uuid: &str,
    current_sig: &str,
) -> ResearchRunDetailDto {
    let params = serde_json::from_str(&rec.params_json).unwrap_or_else(|_| serde_json::json!({}));
    let payload = serde_json::from_str(&rec.payload_json).unwrap_or_else(|_| serde_json::json!({}));
    let db_uuid = extract_db_uuid(&params);
    let db_snapshot_sig = extract_snapshot_sig(&params);
    let is_stale = compute_run_is_stale(
        db_uuid.as_deref(),
        current_uuid,
        db_snapshot_sig.as_deref(),
        current_sig,
    );
    ResearchRunDetailDto {
        run_id: rec.run_id,
        title: rec.title,
        kind: rec.kind,
        script_path: rec.script_path,
        script_hash: rec.script_hash,
        params,
        payload,
        folder: rec.folder,
        created_at: rec.created_at,
        db_uuid,
        current_db_uuid: (!current_uuid.is_empty()).then(|| current_uuid.to_string()),
        db_snapshot_sig,
        current_db_snapshot_sig: current_sig.to_string(),
        is_stale,
    }
}

#[derive(Serialize)]
pub struct ListResearchResponse {
    pub runs: Vec<ResearchRunSummaryDto>,
    pub folders: Vec<String>,
    #[serde(default)]
    pub current_db_uuid: String,
    pub current_db_snapshot_sig: String,
}

pub async fn list_research_runs(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ListResearchQuery>,
) -> ApiResult<Json<ListResearchResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let offset = q.offset.unwrap_or(0);
    let kind = q.kind.filter(|s| !s.trim().is_empty());

    let (runs, folders, current_uuid, current_sig) = tokio::task::spawn_blocking(
        move || -> ApiResult<(Vec<ResearchRunSummaryDto>, Vec<String>, String, String)> {
            let db = db_arc
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            let current_uuid = db.db_uuid().to_string();
            let current_sig = db.db_snapshot_sig();
            let rows = db.list_research_run_summaries(kind.as_deref(), limit, offset)?;
            let folders = db.list_research_run_folders()?;
            Ok((
                rows.into_iter()
                    .map(|r| to_summary(r, &current_uuid, &current_sig))
                    .collect(),
                folders,
                current_uuid,
                current_sig,
            ))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(ListResearchResponse {
        runs,
        folders,
        current_db_uuid: current_uuid,
        current_db_snapshot_sig: current_sig,
    }))
}

pub async fn get_research_run(
    State(state): State<Arc<AppState>>,
    AxumPath(run_id): AxumPath<i64>,
    Query(q): Query<ExpectedDbUuidQuery>,
) -> ApiResult<Json<ResearchRunDetailDto>> {
    let (_p, db_arc) = state.active_db()?;
    let detail = tokio::task::spawn_blocking(move || -> ApiResult<ResearchRunDetailDto> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let current_uuid = db.db_uuid().to_string();
        ensure_expected_db_uuid(&current_uuid, q.expected_db_uuid.as_deref())?;
        let current_sig = db.db_snapshot_sig();
        let rec = db
            .get_research_run(run_id)?
            .ok_or_else(|| ApiError::not_found(format!("research run {run_id} not found")))?;
        Ok(to_detail(rec, &current_uuid, &current_sig))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(detail))
}

#[derive(Deserialize)]
pub struct SaveResearchRunRequest {
    pub title: String,
    pub kind: String,
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub expected_db_uuid: Option<String>,
    #[serde(default)]
    pub params: serde_json::Value,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub pot_report: Option<PotReportResult>,
    #[serde(default)]
    pub pots_request: Option<PotsReportRequest>,
}

fn compute_subject_hash(subject: &pd_stats::Subject) -> String {
    let json = serde_json::to_string(subject).unwrap_or_default();
    let digest = Sha256::digest(json.as_bytes());
    format!("{digest:x}")
}

/// Populate `top_won`, `top_lost`, and `largest_pots` from an existing O(1) pot index without DB scans.
fn enrich_pot_report_top_hands_from_idx(
    db: &pd_storage::Database,
    idx: &pd_stats::pot_report::CachedPotHandIndex,
    report: &mut PotReportResult,
) {
    if let Ok(p) = query_cached_pot_hands(db, idx, None, PotHandsSort::WonDesc, 0, 50) {
        report.top_won = p.items;
    }
    if let Ok(p) = query_cached_pot_hands(db, idx, None, PotHandsSort::LostAsc, 0, 50) {
        report.top_lost = p.items;
    }
    if let Ok(p) = query_cached_pot_hands(db, idx, None, PotHandsSort::PotDesc, 0, 50) {
        report.largest_pots = p.items;
    }
}

/// Instant snapshot save (`POST /api/research/runs`): stores an already-computed report
/// (`subjects_compare`, `pots_report`, `spin_report`, `antifraud_run`, `antifraud_similarity`, etc.)
/// without re-scanning hands.
pub async fn save_research_run(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SaveResearchRunRequest>,
) -> ApiResult<Json<ResearchRunSummaryDto>> {
    let title = req.title.trim().to_string();
    if title.is_empty() {
        return Err(ApiError::bad_request("report title cannot be empty"));
    }
    if title.chars().count() > 240 {
        return Err(ApiError::bad_request("report title exceeds 240 characters"));
    }
    let kind = req.kind.trim().to_string();
    if kind.is_empty()
        || kind.len() > 64
        || !kind
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ApiError::bad_request(
            "invalid report kind (expected 1..=64 ASCII alphanumeric/'_'/'-' characters)",
        ));
    }

    let target_folder = normalize_folder_path(&req.folder);
    let (db_path, db_arc) = state.active_db()?;
    let db_path_str = crate::dto::strip_windows_unc_prefix_str(&db_path.display().to_string());
    let state_cl = state.clone();

    let summary = tokio::task::spawn_blocking(move || -> ApiResult<ResearchRunSummaryDto> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let db_uuid = db.db_uuid().to_string();
        ensure_expected_db_uuid(&db_uuid, req.expected_db_uuid.as_deref())?;
        let db_sig = db.db_snapshot_sig();

        let mut params_val = if kind == "pots_report" {
            if let Some(ref preq) = req.pots_request {
                let mut base = serde_json::to_value(preq)?;
                if let (Some(base_obj), Some(req_obj)) =
                    (base.as_object_mut(), req.params.as_object())
                {
                    for (k, v) in req_obj {
                        base_obj.insert(k.clone(), v.clone());
                    }
                }
                base
            } else if req.params.is_object() {
                req.params
            } else if req.params.is_null() {
                serde_json::json!({})
            } else {
                serde_json::json!({ "value": req.params })
            }
        } else if req.params.is_object() {
            req.params
        } else if req.params.is_null() {
            serde_json::json!({})
        } else {
            serde_json::json!({ "value": req.params })
        };

        let incoming_uuid = extract_db_uuid(&params_val);
        let incoming_sig = extract_db_snapshot_sig(&params_val);
        let incoming_subject_hash = params_val
            .get("resolved_subject_hash")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if let Some(obj) = params_val.as_object_mut() {
            let has_uuid = obj
                .get("db_uuid")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
            if !has_uuid && !db_uuid.is_empty() {
                obj.insert(
                    "db_uuid".to_string(),
                    serde_json::Value::String(db_uuid.clone()),
                );
            }
            let has_sig = obj
                .get("db_snapshot_sig")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
            if !has_sig {
                obj.insert(
                    "db_snapshot_sig".to_string(),
                    serde_json::Value::String(db_sig.clone()),
                );
            }
        }

        let payload_val = if kind == "pots_report" {
            if let Some(mut report) = req.pot_report {
                let sig_matches_live = incoming_sig.as_deref() == Some(db_sig.as_str());
                let uuid_matches_live = incoming_uuid.as_deref().is_none_or(|u| u == db_uuid.as_str());
                if sig_matches_live
                    && uuid_matches_live
                    && report.top_won.is_empty()
                    && report.top_lost.is_empty()
                    && report.largest_pots.is_empty()
                {
                    if let Some(ref preq) = req.pots_request {
                        if let (Ok(spec), Ok((subj, _))) = (
                            build_pot_report_spec(preq),
                            resolve_subject_global(&state_cl, &db, &preq.subject),
                        ) {
                            let live_subj_hash = compute_subject_hash(&subj);
                            let is_dynamic_subject = matches!(
                                preq.subject,
                                SubjectSpec::Alias { .. } | SubjectSpec::Cohort { .. }
                            );
                            let subj_matches = if is_dynamic_subject {
                                incoming_subject_hash.as_deref() == Some(live_subj_hash.as_str())
                            } else {
                                incoming_subject_hash
                                    .as_deref()
                                    .is_none_or(|h| h == live_subj_hash.as_str())
                            };
                            if subj_matches {
                                let pots_key =
                                    pots_report_cache_key(&db_path_str, &db_sig, &subj, &spec);
                                let idx_opt = state_cl
                                    .pots_report_index_cache
                                    .lock()
                                    .ok()
                                    .and_then(|mut c| c.get(&pots_key));
                                if let Some(idx) = idx_opt {
                                    if idx.hands.len() as u64 == report.matched_hands {
                                        enrich_pot_report_top_hands_from_idx(&db, &idx, &mut report);
                                    }
                                }
                            }
                        }
                    }
                }
                pot_report_to_dashboard_json(&title, &report)
            } else {
                req.payload
            }
        } else if kind == "antifraud_run" {
            crate::handlers_antifraud::trim_antifraud_payload_value_for_storage(
                req.payload,
                crate::handlers_antifraud::MAX_SAVED_ANTIFRAUD_CLEAR_ROWS,
            )
        } else {
            req.payload
        };

        let params_json = serde_json::to_string(&params_val)?;
        let payload_json = serde_json::to_string(&payload_val)?;
        if params_json.len().saturating_add(payload_json.len()) > MAX_RESEARCH_PAYLOAD_BYTES {
            return Err(ApiError::bad_request(
                "saved research report exceeds 32 MB limit",
            ));
        }

        let rec = db.create_research_run_in_folder(
            &title,
            &kind,
            "",
            "native_rust",
            &params_json,
            &payload_json,
            &target_folder,
        )?;
        Ok(to_summary(rec, &db_uuid, &db_sig))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(summary))
}

#[derive(Serialize)]
pub struct DeleteResearchResponse {
    pub deleted: bool,
    pub run_id: i64,
}

pub async fn delete_research_run(
    State(state): State<Arc<AppState>>,
    AxumPath(run_id): AxumPath<i64>,
    Query(q): Query<ExpectedDbUuidQuery>,
    headers: HeaderMap,
) -> ApiResult<Json<DeleteResearchResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let expected = q
        .expected_db_uuid
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            headers
                .get("x-expected-db-uuid")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    let deleted = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        ensure_expected_db_uuid(db.db_uuid(), expected.as_deref())?;
        Ok(db.delete_research_run(run_id)?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(DeleteResearchResponse { deleted, run_id }))
}

#[derive(Deserialize)]
pub struct RunScriptRequest {
    pub script_path: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub save_preset_name: Option<String>,
    #[serde(default)]
    pub save_preset_description: Option<String>,
    #[serde(default)]
    pub save_preset_folder: Option<String>,
}

#[derive(Serialize)]
pub struct RunScriptResponse {
    pub exit_code: i32,
    pub success: bool,
    pub duration_ms: f64,
    pub stdout: String,
    pub stderr: String,
    pub new_runs: Vec<ResearchRunSummaryDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_preset: Option<ResearchPresetDto>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResearchPresetDto {
    pub preset_id: i64,
    pub name: String,
    pub kind: String,
    pub script_path: String,
    pub params: serde_json::Value,
    pub description: String,
    pub folder: String,
    pub has_embedded_code: bool,
    pub script_exists: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedded_code_sha256: Option<String>,
    pub embedded_code_trusted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize)]
pub struct ResearchPresetCodeResponse {
    pub preset_id: i64,
    pub name: String,
    pub script_path: String,
    #[serde(default)]
    pub default_args: Vec<String>,
    pub sha256: String,
    pub trusted: bool,
    pub script_code: String,
}

const SETTING_TRUSTED_SCRIPT_HASHES: &str = "trusted_research_script_sha256_json";
const MAX_TRUSTED_SCRIPT_HASHES: usize = 512;

fn script_code_sha256(code: &str) -> String {
    let mut h = Sha256::new();
    h.update(code.as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn extract_preset_args(params: &serde_json::Value) -> Vec<String> {
    params
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn script_execution_sha256(code: &str, args: &[String]) -> String {
    if args.is_empty() {
        return script_code_sha256(code);
    }
    let mut h = Sha256::new();
    h.update(code.as_bytes());
    h.update(b"\0ARGS\0");
    let args_json = serde_json::to_string(args).unwrap_or_else(|_| "[]".to_string());
    h.update(args_json.as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn load_trusted_script_hashes_vec(cfg: &GlobalConfigStore) -> Vec<String> {
    let Ok(Some(raw)) = cfg.get_setting(SETTING_TRUSTED_SCRIPT_HASHES) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<String>>(&raw)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect()
}

fn load_trusted_script_hashes(cfg: &GlobalConfigStore) -> HashSet<String> {
    load_trusted_script_hashes_vec(cfg).into_iter().collect()
}

fn trust_script_hash(cfg: &mut GlobalConfigStore, hash: &str) -> pd_storage::Result<()> {
    let norm = hash.trim().to_ascii_lowercase();
    if norm.len() != 64 || !norm.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(());
    }
    let mut list = load_trusted_script_hashes_vec(cfg);
    list.retain(|x| x != &norm);
    list.push(norm);
    if list.len() > MAX_TRUSTED_SCRIPT_HASHES {
        let drop_n = list.len() - MAX_TRUSTED_SCRIPT_HASHES;
        list.drain(..drop_n);
    }
    let json = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
    cfg.set_setting(SETTING_TRUSTED_SCRIPT_HASHES, &json)
}

fn preset_record_to_dto(
    rec: ScriptPresetRecord,
    trusted_hashes: &HashSet<String>,
) -> ResearchPresetDto {
    let mut params: serde_json::Value =
        serde_json::from_str(&rec.params_json).unwrap_or_else(|_| serde_json::json!({}));
    let default_args = extract_preset_args(&params);
    let imported_from_pack = params
        .get("imported_from_pack")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let embedded_code_sha256 = params
        .get("script_code")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|code| script_execution_sha256(code, &default_args));
    let has_embedded_code = embedded_code_sha256.is_some();
    // Strip raw script_code from lightweight listing payload so preset lists stay tiny & instant
    if let Some(obj) = params.as_object_mut() {
        obj.remove("script_code");
    }
    let trimmed_path = if imported_from_pack {
        ""
    } else {
        rec.script_path.trim()
    };
    let script_exists = !trimmed_path.is_empty() && Path::new(trimmed_path).is_file();
    let embedded_code_trusted = match embedded_code_sha256.as_deref() {
        Some(h) => trusted_hashes.contains(h),
        None => !imported_from_pack && rec.kind != "script" || (!imported_from_pack && script_exists),
    };
    ResearchPresetDto {
        preset_id: rec.preset_id,
        name: rec.name,
        kind: rec.kind,
        script_path: if imported_from_pack { String::new() } else { rec.script_path },
        params,
        description: rec.description,
        folder: rec.folder,
        has_embedded_code,
        script_exists,
        embedded_code_sha256,
        embedded_code_trusted,
        created_at: rec.created_at,
        updated_at: rec.updated_at,
    }
}

fn read_script_code_if_small(path: &Path) -> Option<String> {
    let is_py = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("py"));
    if !is_py {
        return None;
    }
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || meta.len() as usize > MAX_EMBEDDED_SCRIPT_BYTES
    {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
pub struct ListPresetsQuery {
    pub kind: Option<String>,
}

#[derive(Serialize)]
pub struct ListResearchPresetsResponse {
    pub presets: Vec<ResearchPresetDto>,
    pub folders: Vec<String>,
}

pub async fn list_research_presets(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ListPresetsQuery>,
) -> ApiResult<Json<ListResearchPresetsResponse>> {
    let kind = q.kind.filter(|s| !s.trim().is_empty());
    let state_cl = state.clone();
    let (presets, folders) = tokio::task::spawn_blocking(
        move || -> ApiResult<(Vec<ResearchPresetDto>, Vec<String>)> {
            let cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            let rows = cfg.list_script_presets(kind.as_deref())?;
            let trusted_hashes = load_trusted_script_hashes(&cfg);
            let folders = if kind.as_deref() == Some("pots_spot") {
                cfg.list_spot_folders()?
            } else {
                cfg.list_preset_folders()?
            };
            Ok((
                rows.into_iter()
                    .map(|r| preset_record_to_dto(r, &trusted_hashes))
                    .collect(),
                folders,
            ))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(ListResearchPresetsResponse { presets, folders }))
}

#[derive(Deserialize)]
pub struct UpsertResearchPresetRequest {
    pub name: String,
    #[serde(default = "default_script_kind")]
    pub kind: String,
    #[serde(default)]
    pub script_path: String,
    #[serde(default)]
    pub params: serde_json::Value,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub folder: String,
    #[serde(default = "default_true")]
    pub embed_script_code: bool,
}

fn default_script_kind() -> String {
    "script".to_string()
}

pub async fn upsert_research_preset(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpsertResearchPresetRequest>,
) -> ApiResult<Json<ResearchPresetDto>> {
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("preset name cannot be empty"));
    }
    let kind = match req.kind.trim().to_ascii_lowercase().as_str() {
        "compare_matrix" | "compare" | "matrix" => "compare_matrix".to_string(),
        "pots_report" | "pots" | "pot_report" => "pots_report".to_string(),
        "pots_spot" | "my_spot" | "spot" => "pots_spot".to_string(),
        _ => "script".to_string(),
    };
    let script_path = req.script_path.trim().to_string();
    if kind == "script"
        && script_path.is_empty()
        && !req
            .params
            .get("script_code")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    {
        return Err(ApiError::bad_request(
            "script preset requires a script_path or embedded script_code",
        ));
    }

    let folder = normalize_folder_path(&req.folder);
    let state_cl = state.clone();
    let dto = tokio::task::spawn_blocking(move || -> ApiResult<ResearchPresetDto> {
        let mut params_val = if req.params.is_object() {
            req.params
        } else {
            serde_json::json!({})
        };
        if let Some(obj) = params_val.as_object_mut() {
            obj.remove("imported_from_pack");
        }
        let default_args = extract_preset_args(&params_val);
        let mut trusted_disk_hash: Option<String> = None;
        if kind == "script" && req.embed_script_code && !script_path.is_empty() {
            if let Some(code) = read_script_code_if_small(Path::new(&script_path)) {
                trusted_disk_hash = Some(script_execution_sha256(&code, &default_args));
                if let Some(obj) = params_val.as_object_mut() {
                    obj.insert("script_code".to_string(), serde_json::Value::String(code));
                }
            }
        }
        let params_json = serde_json::to_string(&params_val)?;
        let mut cfg = state_cl
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        if let Some(ref h) = trusted_disk_hash {
            trust_script_hash(&mut cfg, h)?;
        }
        let rec = cfg.upsert_script_preset_in_folder(
            &name,
            &kind,
            &script_path,
            &params_json,
            req.description.trim(),
            &folder,
        )?;
        let trusted_hashes = load_trusted_script_hashes(&cfg);
        Ok(preset_record_to_dto(rec, &trusted_hashes))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(dto))
}

#[derive(Serialize)]
pub struct DeleteResearchPresetResponse {
    pub deleted: bool,
    pub preset_id: i64,
}

pub async fn delete_research_preset(
    State(state): State<Arc<AppState>>,
    AxumPath(preset_id): AxumPath<i64>,
) -> ApiResult<Json<DeleteResearchPresetResponse>> {
    let state_cl = state.clone();
    let deleted = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        let mut cfg = state_cl
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        Ok(cfg.delete_script_preset(preset_id)?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(DeleteResearchPresetResponse { deleted, preset_id }))
}

#[derive(Deserialize, Default)]
pub struct RunPresetRequest {
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub approve_script_sha256: Option<String>,
}

#[cfg(windows)]
struct WindowsJobGuard(isize);

#[cfg(windows)]
impl WindowsJobGuard {
    fn attach_pid(pid: u32) -> Option<Self> {
        #[repr(C)]
        #[derive(Default)]
        struct IoCounters {
            read_operation_count: u64,
            write_operation_count: u64,
            other_operation_count: u64,
            read_transfer_count: u64,
            write_transfer_count: u64,
            other_transfer_count: u64,
        }
        #[repr(C)]
        #[derive(Default)]
        struct JobObjectBasicLimitInformation {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }
        #[repr(C)]
        #[derive(Default)]
        struct JobObjectExtendedLimitInformation {
            basic_limit_information: JobObjectBasicLimitInformation,
            io_info: IoCounters,
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory_used: usize,
            peak_job_memory_used: usize,
        }
        #[cfg(target_pointer_width = "64")]
        const _: () = assert!(std::mem::size_of::<JobObjectExtendedLimitInformation>() == 144);

        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
        const PROCESS_SET_QUOTA_AND_TERMINATE: u32 = 0x0101;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateJobObjectW(lp_job_attributes: *const std::ffi::c_void, lp_name: *const u16) -> isize;
            fn SetInformationJobObject(
                h_job: isize,
                job_object_information_class: u32,
                lp_job_object_information: *const std::ffi::c_void,
                cb_job_object_information_length: u32,
            ) -> i32;
            fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> isize;
            fn AssignProcessToJobObject(h_job: isize, h_process: isize) -> i32;
            fn CloseHandle(h_object: isize) -> i32;
        }

        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job == 0 {
                return None;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok_set = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&raw const info).cast(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok_set == 0 {
                CloseHandle(job);
                return None;
            }
            let proc = OpenProcess(PROCESS_SET_QUOTA_AND_TERMINATE, 0, pid);
            if proc == 0 {
                CloseHandle(job);
                return None;
            }
            let ok_assign = AssignProcessToJobObject(job, proc);
            CloseHandle(proc);
            if ok_assign == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Self(job))
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsJobGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn CloseHandle(h_object: isize) -> i32;
            }
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

const DEFAULT_SCRIPT_TIMEOUT_SECS: u64 = 3600;
const MAX_SCRIPT_TIMEOUT_SECS: u64 = 14_400;
const MAX_CAPTURED_STREAM_BYTES: usize = 2 * 1024 * 1024;
static SCRIPT_EXEC_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn resolve_script_timeout_secs(timeout_secs: Option<u64>) -> u64 {
    timeout_secs
        .unwrap_or(DEFAULT_SCRIPT_TIMEOUT_SECS)
        .clamp(1, MAX_SCRIPT_TIMEOUT_SECS)
}

#[derive(Deserialize)]
struct StagedResearchRunFile {
    title: String,
    kind: String,
    #[serde(default)]
    script_path: String,
    #[serde(default)]
    script_hash: String,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    params: serde_json::Value,
    #[serde(default)]
    payload: serde_json::Value,
}

struct ValidatedStagedRun {
    title: String,
    kind: String,
    script_path: String,
    script_hash: String,
    params_json: String,
    payload_json: String,
    folder: String,
}

fn ingest_staged_research_runs(
    db: &pd_storage::Database,
    stage_dir: &Path,
    expected_execution_id: &str,
    norm_target_folder: Option<&str>,
) -> ApiResult<Vec<ResearchRunSummaryDto>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(stage_dir)
        .map_err(|e| ApiError::internal(format!("read staging dir: {e}")))?
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .collect();
    files.sort();

    let current_uuid = db.db_uuid().to_string();
    let current_sig = db.db_snapshot_sig();

    // Pass 1: validate EVERY matching staged artifact atomically before inserting any row.
    let mut validated: Vec<ValidatedStagedRun> = Vec::with_capacity(files.len());
    for path in files {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| ApiError::internal(format!("read staged run {}: {e}", path.display())))?;
        let raw_val: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
            ApiError::bad_request(format!("corrupt staged run JSON {}: {e}", path.display()))
        })?;
        let exec_id = raw_val
            .get("execution_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if exec_id != expected_execution_id {
            continue;
        }
        let staged: StagedResearchRunFile = serde_json::from_value(raw_val).map_err(|e| {
            ApiError::bad_request(format!("invalid staged run schema {}: {e}", path.display()))
        })?;
        let title = staged.title.trim().to_string();
        let kind = staged.kind.trim().to_string();
        if title.is_empty() || title.chars().count() > 240 {
            return Err(ApiError::bad_request(
                "staged research run title must be 1..=240 characters",
            ));
        }
        if !validate_kind_slug(&kind) {
            return Err(ApiError::bad_request(
                "staged research run kind must be 1..=64 [A-Za-z0-9_-] characters",
            ));
        }
        let mut params_val = if staged.params.is_object() {
            staged.params
        } else if staged.params.is_null() {
            serde_json::json!({})
        } else {
            serde_json::json!({ "value": staged.params })
        };
        if let Some(staged_uuid) = extract_db_uuid(&params_val) {
            ensure_expected_db_uuid(&current_uuid, Some(&staged_uuid))?;
        }
        let need_uuid = extract_db_uuid(&params_val).is_none();
        let need_sig = extract_db_snapshot_sig(&params_val).is_none();
        if let Some(obj) = params_val.as_object_mut() {
            // Preserve non-empty read-time `db_uuid` & `db_snapshot_sig` stamped by SDK when the script opened the DB.
            if need_uuid && !current_uuid.is_empty() {
                obj.insert(
                    "db_uuid".to_string(),
                    serde_json::Value::String(current_uuid.clone()),
                );
            }
            if need_sig {
                obj.insert(
                    "db_snapshot_sig".to_string(),
                    serde_json::Value::String(current_sig.clone()),
                );
            }
        }
        let params_json = serde_json::to_string(&params_val)?;
        let payload_json = serde_json::to_string(&staged.payload)?;
        if params_json.len().saturating_add(payload_json.len()) > MAX_RESEARCH_PAYLOAD_BYTES {
            return Err(ApiError::bad_request(
                "staged script research report exceeds 32 MB limit",
            ));
        }
        let staged_folder = normalize_folder_path(&staged.folder);
        let eff_folder = if !staged_folder.is_empty() {
            staged_folder
        } else {
            norm_target_folder.unwrap_or("").to_string()
        };
        validated.push(ValidatedStagedRun {
            title,
            kind,
            script_path: staged.script_path,
            script_hash: staged.script_hash,
            params_json,
            payload_json,
            folder: eff_folder,
        });
    }

    // Pass 2: insert all validated runs.
    let mut out = Vec::with_capacity(validated.len());
    for item in validated {
        let rec = db.create_research_run_in_folder(
            &item.title,
            &item.kind,
            &item.script_path,
            &item.script_hash,
            &item.params_json,
            &item.payload_json,
            &item.folder,
        )?;
        out.push(to_summary(rec, &current_uuid, &current_sig));
    }
    Ok(out)
}

fn open_script_spill_log(
    execution_id: &str,
    label: &str,
    initial_bytes: &[u8],
) -> Option<(PathBuf, std::io::BufWriter<std::fs::File>)> {
    use std::io::Write as _;
    let dir = std::env::temp_dir().join("bulochka-h5-script-logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{execution_id}_{label}.log"));
    let file = std::fs::File::create(&path).ok()?;
    let mut writer = std::io::BufWriter::new(file);
    let _ = writer.write_all(initial_bytes);
    Some((path, writer))
}

async fn read_capped_stream<R: tokio::io::AsyncRead + Unpin>(
    mut reader: Option<R>,
    max_bytes: usize,
    execution_id: String,
    label: &'static str,
) -> String {
    let Some(mut r) = reader.take() else {
        return String::new();
    };
    let mut kept: Vec<u8> = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut spill_file: Option<(PathBuf, std::io::BufWriter<std::fs::File>)> = None;
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n_res = std::future::poll_fn(|cx| {
            let mut rbuf = tokio::io::ReadBuf::new(&mut buf);
            match std::pin::Pin::new(&mut r).poll_read(cx, &mut rbuf) {
                std::task::Poll::Ready(Ok(())) => std::task::Poll::Ready(Ok(rbuf.filled().len())),
                std::task::Poll::Ready(Err(e)) => std::task::Poll::Ready(Err(e)),
                std::task::Poll::Pending => std::task::Poll::Pending,
            }
        })
        .await;
        match n_res {
            Ok(0) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                total_bytes += n as u64;
                if kept.len() < max_bytes {
                    let room = max_bytes - kept.len();
                    let take = n.min(room);
                    kept.extend_from_slice(&chunk[..take]);
                    if take < n {
                        if spill_file.is_none() {
                            spill_file = open_script_spill_log(&execution_id, label, &kept);
                        }
                        if let Some((_, ref mut w)) = spill_file {
                            use std::io::Write as _;
                            let _ = w.write_all(&chunk[take..]);
                        }
                    }
                } else {
                    if spill_file.is_none() {
                        spill_file = open_script_spill_log(&execution_id, label, &kept);
                    }
                    if let Some((_, ref mut w)) = spill_file {
                        use std::io::Write as _;
                        let _ = w.write_all(chunk);
                    }
                }
            }
            Err(_) => break,
        }
    }
    let mut s = String::from_utf8_lossy(&kept).into_owned();
    if total_bytes as usize > max_bytes {
        if let Some((path, mut w)) = spill_file {
            use std::io::Write as _;
            let _ = w.flush();
            s.push_str(&format!(
                "\n...[truncated to {} MiB in response; total {} bytes, full log: {}]",
                max_bytes / (1024 * 1024),
                total_bytes,
                path.display()
            ));
        } else {
            s.push_str(&format!(
                "\n...[truncated to {} MiB; total {} bytes]",
                max_bytes / (1024 * 1024),
                total_bytes
            ));
        }
    }
    s
}

// Unix installations may only provide python3. Fall back only when spawning
// fails with ENOENT. Never run an approved script twice after it has started.
pub(crate) fn launch_python<T>(
    mut spawn: impl FnMut(&str) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let first = spawn("python");
    #[cfg(unix)]
    if matches!(&first, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return spawn("python3");
    }
    first
}

async fn execute_python_research_script(
    state: &Arc<AppState>,
    script_path: PathBuf,
    args: Vec<String>,
    timeout_secs: u64,
    target_folder: Option<String>,
) -> ApiResult<RunScriptResponse> {
    if !script_path.is_file() {
        return Err(ApiError::not_found(format!(
            "script not found at {}",
            script_path.display()
        )));
    }

    let (db_path, db_arc) = state.active_db()?;
    let dll_opt = state.resolve_dll_path();
    let sdk_dir_opt = state.resolve_python_sdk_dir();
    let timeout = Duration::from_secs(timeout_secs.clamp(1, MAX_SCRIPT_TIMEOUT_SECS));

    let seq = SCRIPT_EXEC_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let execution_id = format!("exec_{ts_ms}_{}_{seq}", std::process::id());
    let stage_dir = tempfile::Builder::new()
        .prefix("pd_script_stage_")
        .tempdir()
        .map_err(|e| ApiError::internal(format!("failed to create script staging dir: {e}")))?;

    let t0 = Instant::now();
    let mut child = launch_python(|executable| {
        let mut cmd = tokio::process::Command::new(executable);
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd.kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.arg(&script_path);
        for a in &args {
            cmd.arg(a);
        }
        cmd.env("POKERDESK_DB", &db_path);
        cmd.env("POKERDESK_READ_ONLY", "1");
        cmd.env("POKERDESK_EXECUTION_ID", &execution_id);
        cmd.env("POKERDESK_RUN_OUTPUT_DIR", stage_dir.path());
        if let Some(ref dll) = dll_opt {
            cmd.env("POKERDESK_DLL", dll);
        }
        if !state.config_path.as_os_str().is_empty() {
            let abs_cfg = crate::state::absolutize_config_path(state.config_path.clone());
            cmd.env("HAND2NOTE5_CONFIG_DIR", abs_cfg);
        }
        if let Some(ref sdk_dir) = sdk_dir_opt {
            let sep = if cfg!(windows) { ";" } else { ":" };
            let next_pp = match std::env::var("PYTHONPATH") {
                Ok(existing) if !existing.trim().is_empty() => {
                    format!("{}{sep}{existing}", sdk_dir.display())
                }
                _ => sdk_dir.display().to_string(),
            };
            cmd.env("PYTHONPATH", next_pp);
        }
        cmd.env("PYTHONIOENCODING", "utf-8");
        cmd.spawn()
    })
    .map_err(|e| ApiError::internal(format!("failed to spawn python: {e}")))?;
    #[cfg(windows)]
    let _job_guard = child.id().and_then(WindowsJobGuard::attach_pid);

    let stdout_task = tokio::spawn(read_capped_stream(
        child.stdout.take(),
        MAX_CAPTURED_STREAM_BYTES,
        execution_id.clone(),
        "stdout",
    ));
    let stderr_task = tokio::spawn(read_capped_stream(
        child.stderr.take(),
        MAX_CAPTURED_STREAM_BYTES,
        execution_id.clone(),
        "stderr",
    ));

    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(res) => res.map_err(|e| ApiError::internal(format!("failed to await python: {e}")))?,
        Err(_) => {
            let _ = child.kill().await;
            stdout_task.abort();
            stderr_task.abort();
            return Err(ApiError::bad_request(format!(
                "script timed out after {} seconds",
                timeout.as_secs()
            )));
        }
    };

    let duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let exit_code = status.code().unwrap_or(-1);
    let success = status.success();
    let stdout = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default();

    let new_runs = if success {
        let norm_target_folder = target_folder
            .as_deref()
            .map(normalize_folder_path)
            .filter(|s| !s.is_empty());
        let stage_path = stage_dir.path().to_path_buf();
        let exec_id_cl = execution_id.clone();
        tokio::task::spawn_blocking(move || -> ApiResult<Vec<ResearchRunSummaryDto>> {
            let db = db_arc
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            ingest_staged_research_runs(
                &db,
                &stage_path,
                &exec_id_cl,
                norm_target_folder.as_deref(),
            )
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??
    } else {
        Vec::new()
    };

    Ok(RunScriptResponse {
        exit_code,
        success,
        duration_ms,
        stdout,
        stderr,
        new_runs,
        saved_preset: None,
    })
}

pub async fn get_research_preset_code(
    State(state): State<Arc<AppState>>,
    AxumPath(preset_id): AxumPath<i64>,
) -> ApiResult<Json<ResearchPresetCodeResponse>> {
    let state_cl = state.clone();
    let dto = tokio::task::spawn_blocking(move || -> ApiResult<ResearchPresetCodeResponse> {
        let cfg = state_cl
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        let rec = cfg
            .get_script_preset(preset_id)?
            .ok_or_else(|| ApiError::not_found(format!("research preset {preset_id} not found")))?;
        let params: serde_json::Value =
            serde_json::from_str(&rec.params_json).unwrap_or_else(|_| serde_json::json!({}));
        let Some(code) = params
            .get("script_code")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
        else {
            return Err(ApiError::not_found(format!(
                "research preset {preset_id} has no embedded Python script code"
            )));
        };
        let default_args = extract_preset_args(&params);
        let imported_from_pack = params
            .get("imported_from_pack")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let sha256 = script_execution_sha256(&code, &default_args);
        let trusted_hashes = load_trusted_script_hashes(&cfg);
        let trusted = trusted_hashes.contains(&sha256);
        Ok(ResearchPresetCodeResponse {
            preset_id: rec.preset_id,
            name: rec.name,
            script_path: if imported_from_pack { String::new() } else { rec.script_path },
            default_args,
            sha256,
            trusted,
            script_code: code,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
    Ok(Json(dto))
}

pub async fn run_research_preset(
    State(state): State<Arc<AppState>>,
    AxumPath(preset_id): AxumPath<i64>,
    body: Option<Json<RunPresetRequest>>,
) -> ApiResult<Json<RunScriptResponse>> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let approve_hash = req.approve_script_sha256.clone();
    let req_args = req.args.clone();
    let state_cl = state.clone();
    let (script_path, args, preset_folder) = tokio::task::spawn_blocking(
        move || -> ApiResult<(PathBuf, Vec<String>, String)> {
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            let rec = cfg
                .get_script_preset(preset_id)?
                .ok_or_else(|| ApiError::not_found(format!("research preset {preset_id} not found")))?;
            if rec.kind != "script" {
                return Err(ApiError::bad_request(
                    "only Python script presets can be executed via /run",
                ));
            }
            let params: serde_json::Value =
                serde_json::from_str(&rec.params_json).unwrap_or_else(|_| serde_json::json!({}));
            let default_args = extract_preset_args(&params);
            let imported_from_pack = params
                .get("imported_from_pack")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let effective_args = req_args.unwrap_or(default_args);

            let direct = PathBuf::from(rec.script_path.trim());
            if !imported_from_pack && !rec.script_path.trim().is_empty() && direct.is_file() {
                return Ok((direct, effective_args, rec.folder));
            }
            if let Some(code) = params.get("script_code").and_then(|v| v.as_str()) {
                if !code.trim().is_empty() {
                    let exec_hash = script_execution_sha256(code, &effective_args);
                    let trusted_hashes = load_trusted_script_hashes(&cfg);
                    if !trusted_hashes.contains(&exec_hash) {
                        let approved = approve_hash
                            .as_deref()
                            .is_some_and(|h| h.trim().eq_ignore_ascii_case(&exec_hash));
                        if approved {
                            trust_script_hash(&mut cfg, &exec_hash)?;
                        } else {
                            return Err(ApiError::with_status(
                                StatusCode::CONFLICT,
                                "SCRIPT_APPROVAL_REQUIRED",
                                format!(
                                    "Требуется подтверждение запуска встроенного Python-скрипта (sha256: {exec_hash})"
                                ),
                            ));
                        }
                    }
                    let cache_dir = state_cl.preset_scripts_dir();
                    std::fs::create_dir_all(&cache_dir).map_err(|e| {
                        ApiError::internal(format!("cannot create preset scripts dir: {e}"))
                    })?;
                    let mat_path = cache_dir.join(format!("preset_{}.py", rec.preset_id));
                    std::fs::write(&mat_path, code).map_err(|e| {
                        ApiError::internal(format!("cannot write embedded script: {e}"))
                    })?;
                    return Ok((mat_path, effective_args, rec.folder));
                }
            }
            if imported_from_pack {
                return Err(ApiError::bad_request(
                    "imported script preset has no embedded Python script code",
                ));
            }
            Err(ApiError::not_found(format!(
                "script file '{}' not found and preset has no embedded copy",
                rec.script_path
            )))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let target_folder = req
        .folder
        .filter(|s| !s.trim().is_empty())
        .or_else(|| if preset_folder.is_empty() { None } else { Some(preset_folder) });
    let resp = execute_python_research_script(
        &state,
        script_path,
        args,
        resolve_script_timeout_secs(req.timeout_secs),
        target_folder,
    )
    .await?;
    Ok(Json(resp))
}

pub async fn run_research_script(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RunScriptRequest>,
) -> ApiResult<Json<RunScriptResponse>> {
    let script_str = req.script_path.trim().to_string();
    if script_str.is_empty() {
        return Err(ApiError::bad_request("script_path cannot be empty"));
    }
    let script_path = PathBuf::from(&script_str);
    let mut resp = execute_python_research_script(
        &state,
        script_path.clone(),
        req.args.clone(),
        resolve_script_timeout_secs(req.timeout_secs),
        req.folder.clone(),
    )
    .await?;

    if let Some(preset_name) = req
        .save_preset_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    {
        let desc = req
            .save_preset_description
            .unwrap_or_default()
            .trim()
            .to_string();
        let preset_folder = normalize_folder_path(
            req.save_preset_folder
                .as_deref()
                .or(req.folder.as_deref())
                .unwrap_or(""),
        );
        let args_cl = req.args.clone();
        let state_cl = state.clone();
        let saved = tokio::task::spawn_blocking(move || -> ApiResult<ResearchPresetDto> {
            let mut params_val = serde_json::json!({ "args": args_cl });
            let mut trusted_disk_hash: Option<String> = None;
            if let Some(code) = read_script_code_if_small(&script_path) {
                trusted_disk_hash = Some(script_execution_sha256(&code, &args_cl));
                if let Some(obj) = params_val.as_object_mut() {
                    obj.insert("script_code".to_string(), serde_json::Value::String(code));
                }
            }
            let params_json = serde_json::to_string(&params_val)?;
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            if let Some(ref h) = trusted_disk_hash {
                trust_script_hash(&mut cfg, h)?;
            }
            let rec = cfg.upsert_script_preset_in_folder(
                &preset_name,
                "script",
                &script_str,
                &params_json,
                &desc,
                &preset_folder,
            )?;
            let trusted_hashes = load_trusted_script_hashes(&cfg);
            Ok(preset_record_to_dto(rec, &trusted_hashes))
        })
        .await
        .map_err(|e| ApiError::internal(format!("join error: {e}")))??;
        resp.saved_preset = Some(saved);
    }

    Ok(Json(resp))
}

// ============================================================================
// POST /api/research/compare — Live Subjects x Stats Research Matrix
// ============================================================================

#[derive(Clone, Deserialize, Serialize)]
pub struct CompareSubjectItemReq {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    pub spec: SubjectSpec,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct CompareStatItemReq {
    pub stat_id: String,
    #[serde(default)]
    pub popup_id: Option<i64>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub min_sample: Option<u64>,
    #[serde(default)]
    pub decimals: Option<usize>,
}

#[derive(Deserialize)]
pub struct CompareSubjectsRequest {
    #[serde(default)]
    pub title: Option<String>,
    pub subjects: Vec<CompareSubjectItemReq>,
    pub stats: Vec<CompareStatItemReq>,
    #[serde(default)]
    pub popup_ids: Vec<i64>,
    #[serde(default)]
    pub reference_subject_id: Option<String>,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub max_sample_hands: Option<usize>,
    #[serde(default)]
    pub transposed: bool,
    #[serde(default)]
    pub save: bool,
    #[serde(default)]
    pub folder: Option<String>,
}

fn copy_stat_with_deps(
    src: &StatRegistry,
    dst: &mut StatRegistry,
    stat_id: &str,
    visited: &mut HashSet<String>,
) {
    crate::state::copy_stat_tree_into(src, dst, stat_id, visited);
}

#[derive(Serialize)]
pub struct CompareSubjectsResponse {
    pub eval_ms: f64,
    pub saved_run_id: Option<i64>,
    #[serde(default)]
    pub db_uuid: String,
    pub db_snapshot_sig: String,
    pub payload: SubjectsComparePayload,
}

pub async fn compare_subjects(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CompareSubjectsRequest>,
) -> ApiResult<Json<CompareSubjectsResponse>> {
    if req.subjects.is_empty() {
        return Err(ApiError::bad_request("select at least one subject"));
    }
    if req.stats.is_empty() {
        return Err(ApiError::bad_request("select at least one stat"));
    }
    if req.subjects.len() > 24 {
        return Err(ApiError::bad_request("maximum 24 subjects per matrix"));
    }
    if req.stats.len() > 150 {
        return Err(ApiError::bad_request("maximum 150 stats per matrix"));
    }
    let mut seen_subject_ids: HashSet<&str> = HashSet::with_capacity(req.subjects.len());
    for s in &req.subjects {
        let sid = s.id.trim();
        if sid.is_empty() {
            return Err(ApiError::bad_request("subject id cannot be empty"));
        }
        if !seen_subject_ids.insert(sid) {
            return Err(ApiError::bad_request(format!(
                "duplicate subject id '{sid}'"
            )));
        }
    }
    let norm_ref_subject_id = req
        .reference_subject_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref ref_id) = norm_ref_subject_id {
        if !seen_subject_ids.contains(ref_id.as_str()) {
            return Err(ApiError::bad_request(format!(
                "unknown reference_subject_id '{ref_id}'"
            )));
        }
    }

    let (_p, db_arc) = state.active_db()?;
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("subjects comparison cancelled by client"));
    }
    let state_cl = state.clone();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<CompareSubjectsResponse> {
        let _permit = permit;
        let is_aborted = || client_cancelled.load(Ordering::Relaxed);
        if is_aborted() {
            return Err(ApiError::cancelled("subjects comparison cancelled by client"));
        }
        let t0 = Instant::now();
        let mut reg = state_cl.build_registry_with_custom_stats();
        let mut loaded_popups: HashMap<i64, Arc<CachedPopup>> = HashMap::new();
        for &pid in &req.popup_ids {
            if !loaded_popups.contains_key(&pid) {
                loaded_popups.insert(pid, state_cl.load_cached_popup(pid)?);
            }
        }
        for st in &req.stats {
            if let Some(pid) = st.popup_id {
                if !loaded_popups.contains_key(&pid) {
                    loaded_popups.insert(pid, state_cl.load_cached_popup(pid)?);
                }
            }
        }

        let mut resolved_stat_ids: Vec<String> = Vec::with_capacity(req.stats.len());
        let mut copied: HashSet<String> = HashSet::new();
        for st in &req.stats {
            if let Some(pid) = st.popup_id {
                if let Some(cached) = loaded_popups.get(&pid) {
                    if let Some(rid) = resolve_stat_id_in_registry(&cached.registry, &st.stat_id) {
                        copy_stat_with_deps(&cached.registry, &mut reg, &rid, &mut copied);
                        resolved_stat_ids.push(rid);
                        continue;
                    }
                }
            }
            if let Some(rid) = resolve_stat_id_in_registry(&reg, &st.stat_id) {
                resolved_stat_ids.push(rid);
                continue;
            }
            // Search explicitly requested popups
            let mut found = None;
            for cached in loaded_popups.values() {
                if let Some(rid) = resolve_stat_id_in_registry(&cached.registry, &st.stat_id) {
                    copy_stat_with_deps(&cached.registry, &mut reg, &rid, &mut copied);
                    found = Some(rid);
                    break;
                }
            }
            if let Some(rid) = found {
                resolved_stat_ids.push(rid);
                continue;
            }
            // Auto-discover H2N3 popup stat if caller omitted popup_id
            if looks_like_h2n_stat_id(&st.stat_id) {
                if let Some(cached) = state_cl.find_popup_for_stat(&st.stat_id)? {
                    if let Some(rid) = resolve_stat_id_in_registry(&cached.registry, &st.stat_id) {
                        copy_stat_with_deps(&cached.registry, &mut reg, &rid, &mut copied);
                        resolved_stat_ids.push(rid);
                        continue;
                    }
                }
            }
            resolved_stat_ids.push(st.stat_id.clone());
        }

        let (title, payload, db_uuid, db_sig, saved_run_id) = {
            let db = db_arc
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            let db_uuid = db.db_uuid().to_string();
            let db_sig = db.db_snapshot_sig();
            let base_filter = build_query_filter(req.filter.as_ref())?;

            let mut resolved_subjects = Vec::with_capacity(req.subjects.len());
            for s in &req.subjects {
                let (subject, default_label) = resolve_subject_global(&state_cl, &db, &s.spec)?;
                let label = s
                    .label
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .unwrap_or(&default_label)
                    .to_string();
                resolved_subjects.push(CompareSubjectSpec {
                    id: s.id.trim().to_string(),
                    label,
                    subject,
                    filter_override: None,
                });
            }

            let resolved_stats: Vec<CompareStatRowSpec> = req
                .stats
                .iter()
                .zip(resolved_stat_ids.into_iter())
                .map(|(st, resolved_id)| CompareStatRowSpec {
                    stat_id: resolved_id.clone(),
                    label: st
                        .label
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .unwrap_or(&resolved_id)
                        .to_string(),
                    min_sample: st.min_sample,
                    decimals: st.decimals.unwrap_or(1),
                })
                .collect();

            let title = req
                .title
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    resolved_subjects
                        .iter()
                        .take(4)
                        .map(|s| s.label.as_str())
                        .collect::<Vec<_>>()
                        .join(" vs ")
                });

            let spec = SubjectsCompareSpec {
                title: title.clone(),
                base_filter,
                subjects: resolved_subjects,
                stats: resolved_stats,
                reference_subject_id: norm_ref_subject_id.clone(),
                max_sample_hands: req.max_sample_hands.unwrap_or(25).min(60),
            };

            let payload = build_subjects_compare_cancellable(&db, &reg, &spec, &is_aborted)?;
            let eval_ms_so_far = t0.elapsed().as_secs_f64() * 1000.0;
            let saved_run_id = if req.save {
                let params = serde_json::json!({
                    "subjects": req.subjects,
                    "stats": req.stats,
                    "subject_labels": payload.subjects.iter().map(|(_, l)| l.clone()).collect::<Vec<_>>(),
                    "stats_count": payload.rows.len(),
                    "reference_subject_id": payload.reference_subject_id,
                    "filter": req.filter,
                    "transposed": req.transposed,
                    "eval_ms": eval_ms_so_far,
                    "db_uuid": db_uuid,
                    "db_snapshot_sig": db_sig,
                });
                let params_json = serde_json::to_string(&params)?;
                let payload_json = serde_json::to_string(&payload)?;
                let target_folder = req
                    .folder
                    .as_deref()
                    .map(normalize_folder_path)
                    .unwrap_or_default();
                let rec = db.create_research_run_in_folder(
                    &title,
                    "subjects_compare",
                    "",
                    "native_rust",
                    &params_json,
                    &payload_json,
                    &target_folder,
                )?;
                Some(rec.run_id)
            } else {
                None
            };
            (title, payload, db_uuid, db_sig, saved_run_id)
        };
        let _ = title;

        Ok(CompareSubjectsResponse {
            eval_ms: t0.elapsed().as_secs_f64() * 1000.0,
            saved_run_id,
            db_uuid,
            db_snapshot_sig: db_sig,
            payload,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// Spin & Go / Twister / BLAST Analytics (`POST /api/research/spin-report`)
// ============================================================================

#[derive(Deserialize, Default)]
pub struct SpinReportRequest {
    #[serde(default)]
    pub subject: SubjectSpec,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub max_games_listed: Option<usize>,
    #[serde(default)]
    pub save: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub folder: Option<String>,
}

#[derive(Serialize)]
pub struct SpinReportResponse {
    #[serde(flatten)]
    pub report: SpinAnalyticsReport,
    pub effective_filter: FilterSpec,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_run_id: Option<i64>,
    #[serde(default)]
    pub db_uuid: String,
    pub db_snapshot_sig: String,
}

pub async fn spin_report(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SpinReportRequest>,
) -> ApiResult<Json<SpinReportResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("spin report cancelled by client"));
    }

    let state_cl = state.clone();
    let max_games = req.max_games_listed.unwrap_or(200).min(1000);

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<SpinReportResponse> {
        let _permit = permit;
        let is_aborted = || client_cancelled.load(Ordering::Relaxed);
        if is_aborted() {
            return Err(ApiError::cancelled("spin report cancelled by client"));
        }
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let db_uuid = db.db_uuid().to_string();
        let db_sig = db.db_snapshot_sig();
        let (subject, subject_label) = resolve_subject_global(&state_cl, &db, &req.subject)?;
        let mut effective_filter = req.filter.clone().unwrap_or_default();
        effective_filter.game_formats = vec!["blast_spin".to_string()];
        let qf = build_query_filter(Some(&effective_filter))?;
        let report = build_spin_analytics_report_cancellable(
            &db,
            &subject,
            subject_label,
            &qf,
            max_games,
            &is_aborted,
        )?;
        let saved_run_id = if req.save {
            let run_title = req
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Спины · {}", report.subject_label));
            let target_folder = normalize_folder_path(req.folder.as_deref().unwrap_or(""));
            let params_val = serde_json::json!({
                "subject": req.subject,
                "subject_label": report.subject_label,
                "filter": effective_filter,
                "eval_ms": report.eval_ms,
                "db_uuid": db_uuid,
                "db_snapshot_sig": db_sig,
            });
            let params_json = serde_json::to_string(&params_val)?;
            let payload_json = serde_json::to_string(&report)?;
            let rec = db.create_research_run_in_folder(
                &run_title,
                "spin_report",
                "",
                "native_rust",
                &params_json,
                &payload_json,
                &target_folder,
            )?;
            Some(rec.run_id)
        } else {
            None
        };
        Ok(SpinReportResponse {
            report,
            effective_filter,
            saved_run_id,
            db_uuid,
            db_snapshot_sig: db_sig,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// Nested Folders & Subfolders for Templates (`presets`) & Per-DB Reports (`runs`)
// ============================================================================

#[derive(Deserialize)]
pub struct FolderScopeQuery {
    #[serde(default = "default_runs_scope")]
    pub scope: String,
}

fn default_runs_scope() -> String {
    "runs".to_string()
}

#[derive(Serialize)]
pub struct ResearchFoldersResponse {
    pub scope: String,
    pub folders: Vec<String>,
}

#[derive(Deserialize)]
pub struct CreateFolderRequest {
    #[serde(default = "default_runs_scope")]
    pub scope: String,
    pub folder: String,
    #[serde(default)]
    pub expected_db_uuid: Option<String>,
}

#[derive(Deserialize)]
pub struct RenameFolderRequest {
    #[serde(default = "default_runs_scope")]
    pub scope: String,
    pub old_folder: String,
    pub new_folder: String,
    #[serde(default)]
    pub expected_db_uuid: Option<String>,
}

#[derive(Deserialize)]
pub struct DeleteFolderRequest {
    #[serde(default = "default_runs_scope")]
    pub scope: String,
    pub folder: String,
    #[serde(default)]
    pub expected_db_uuid: Option<String>,
}

#[derive(Deserialize)]
pub struct MoveItemFolderRequest {
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub expected_db_uuid: Option<String>,
}

#[derive(Serialize)]
pub struct MoveItemFolderResponse {
    pub updated: bool,
    pub id: i64,
    pub folder: String,
}

fn parse_folder_scope(raw: &str) -> ApiResult<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "presets" | "preset" | "templates" | "template" => Ok("presets"),
        "runs" | "run" | "reports" | "report" => Ok("runs"),
        "spots" | "spot" | "pots_spot" | "pots_spots" => Ok("spots"),
        "aliases" | "alias" => Ok("aliases"),
        "cohorts" | "cohort" => Ok("cohorts"),
        other => Err(ApiError::bad_request(format!(
            "unknown folder scope '{other}' (expected 'presets', 'runs', 'spots', 'aliases', or 'cohorts')"
        ))),
    }
}

pub async fn list_research_folders(
    State(state): State<Arc<AppState>>,
    Query(q): Query<FolderScopeQuery>,
) -> ApiResult<Json<ResearchFoldersResponse>> {
    let scope = parse_folder_scope(&q.scope)?;
    let folders = match scope {
        "presets" | "spots" | "aliases" => {
            let state_cl = state.clone();
            tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
                let cfg = state_cl
                    .global_config
                    .lock()
                    .map_err(|_| ApiError::internal("global config lock poisoned"))?;
                Ok(match scope {
                    "spots" => cfg.list_spot_folders()?,
                    "aliases" => cfg.list_alias_folders()?,
                    _ => cfg.list_preset_folders()?,
                })
            })
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))??
        }
        _ => {
            let (_p, db_arc) = state.active_db()?;
            let is_cohorts = scope == "cohorts";
            tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
                let db = db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                Ok(if is_cohorts {
                    db.list_cohort_folders()?
                } else {
                    db.list_research_run_folders()?
                })
            })
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))??
        }
    };
    Ok(Json(ResearchFoldersResponse {
        scope: scope.to_string(),
        folders,
    }))
}

pub async fn create_research_folder(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateFolderRequest>,
) -> ApiResult<Json<ResearchFoldersResponse>> {
    let scope = parse_folder_scope(&req.scope)?;
    let norm = normalize_folder_path(&req.folder);
    if norm.is_empty() {
        return Err(ApiError::bad_request("folder name cannot be empty"));
    }
    let folders = match scope {
        "presets" | "spots" | "aliases" => {
            let state_cl = state.clone();
            tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
                let mut cfg = state_cl
                    .global_config
                    .lock()
                    .map_err(|_| ApiError::internal("global config lock poisoned"))?;
                Ok(match scope {
                    "spots" => cfg.create_spot_folder(&norm)?,
                    "aliases" => cfg.create_alias_folder(&norm)?,
                    _ => cfg.create_preset_folder(&norm)?,
                })
            })
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))??
        }
        _ => {
            let (_p, db_arc) = state.active_db()?;
            let is_cohorts = scope == "cohorts";
            let expected_uuid = req.expected_db_uuid;
            tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
                let db = db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                ensure_expected_db_uuid(db.db_uuid(), expected_uuid.as_deref())?;
                Ok(if is_cohorts {
                    db.create_cohort_folder(&norm)?
                } else {
                    db.create_research_run_folder(&norm)?
                })
            })
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))??
        }
    };
    Ok(Json(ResearchFoldersResponse {
        scope: scope.to_string(),
        folders,
    }))
}

pub async fn rename_research_folder(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RenameFolderRequest>,
) -> ApiResult<Json<ResearchFoldersResponse>> {
    let scope = parse_folder_scope(&req.scope)?;
    let old_norm = normalize_folder_path(&req.old_folder);
    let new_norm = normalize_folder_path(&req.new_folder);
    if old_norm.is_empty() || new_norm.is_empty() {
        return Err(ApiError::bad_request(
            "old_folder and new_folder cannot be empty",
        ));
    }
    if new_norm.starts_with(&format!("{old_norm}/")) {
        return Err(ApiError::bad_request(
            "cannot move a folder inside its own subfolder",
        ));
    }
    let folders = match scope {
        "presets" | "spots" | "aliases" => {
            let state_cl = state.clone();
            tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
                let mut cfg = state_cl
                    .global_config
                    .lock()
                    .map_err(|_| ApiError::internal("global config lock poisoned"))?;
                Ok(match scope {
                    "spots" => cfg.rename_spot_folder(&old_norm, &new_norm)?,
                    "aliases" => cfg.rename_alias_folder(&old_norm, &new_norm)?,
                    _ => cfg.rename_preset_folder(&old_norm, &new_norm)?,
                })
            })
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))??
        }
        _ => {
            let (_p, db_arc) = state.active_db()?;
            let is_cohorts = scope == "cohorts";
            let expected_uuid = req.expected_db_uuid;
            tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
                let db = db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                ensure_expected_db_uuid(db.db_uuid(), expected_uuid.as_deref())?;
                Ok(if is_cohorts {
                    db.rename_cohort_folder(&old_norm, &new_norm)?
                } else {
                    db.rename_research_run_folder(&old_norm, &new_norm)?
                })
            })
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))??
        }
    };
    Ok(Json(ResearchFoldersResponse {
        scope: scope.to_string(),
        folders,
    }))
}

pub async fn delete_research_folder(
    State(state): State<Arc<AppState>>,
    Json(req): Json<DeleteFolderRequest>,
) -> ApiResult<Json<ResearchFoldersResponse>> {
    let scope = parse_folder_scope(&req.scope)?;
    let norm = normalize_folder_path(&req.folder);
    if norm.is_empty() {
        return Err(ApiError::bad_request("folder path cannot be empty"));
    }
    let folders = match scope {
        "presets" | "spots" | "aliases" => {
            let state_cl = state.clone();
            tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
                let mut cfg = state_cl
                    .global_config
                    .lock()
                    .map_err(|_| ApiError::internal("global config lock poisoned"))?;
                Ok(match scope {
                    "spots" => cfg.delete_spot_folder(&norm)?,
                    "aliases" => cfg.delete_alias_folder(&norm)?,
                    _ => cfg.delete_preset_folder(&norm)?,
                })
            })
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))??
        }
        _ => {
            let (_p, db_arc) = state.active_db()?;
            let is_cohorts = scope == "cohorts";
            let expected_uuid = req.expected_db_uuid;
            tokio::task::spawn_blocking(move || -> ApiResult<Vec<String>> {
                let db = db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                ensure_expected_db_uuid(db.db_uuid(), expected_uuid.as_deref())?;
                Ok(if is_cohorts {
                    db.delete_cohort_folder(&norm)?
                } else {
                    db.delete_research_run_folder(&norm)?
                })
            })
            .await
            .map_err(|e| ApiError::internal(format!("join error: {e}")))??
        }
    };
    Ok(Json(ResearchFoldersResponse {
        scope: scope.to_string(),
        folders,
    }))
}

pub async fn move_research_preset_folder(
    State(state): State<Arc<AppState>>,
    AxumPath(preset_id): AxumPath<i64>,
    Json(req): Json<MoveItemFolderRequest>,
) -> ApiResult<Json<MoveItemFolderResponse>> {
    let folder = normalize_folder_path(&req.folder);
    let folder_cl = folder.clone();
    let state_cl = state.clone();
    let updated = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        let mut cfg = state_cl
            .global_config
            .lock()
            .map_err(|_| ApiError::internal("global config lock poisoned"))?;
        Ok(cfg.set_script_preset_folder(preset_id, &folder_cl)?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(MoveItemFolderResponse {
        updated,
        id: preset_id,
        folder,
    }))
}

pub async fn move_research_run_folder(
    State(state): State<Arc<AppState>>,
    AxumPath(run_id): AxumPath<i64>,
    Json(req): Json<MoveItemFolderRequest>,
) -> ApiResult<Json<MoveItemFolderResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let folder = normalize_folder_path(&req.folder);
    let folder_cl = folder.clone();
    let expected_uuid = req.expected_db_uuid;
    let updated = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        ensure_expected_db_uuid(db.db_uuid(), expected_uuid.as_deref())?;
        Ok(db.set_research_run_folder(run_id, &folder_cl)?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(MoveItemFolderResponse {
        updated,
        id: run_id,
        folder,
    }))
}

// ============================================================================
// Single Computed Report Portable Export & Import (`.pdreport.json`)
// ============================================================================

pub const PORTABLE_REPORT_FORMAT: &str = "hand2note5-research-report/v1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PortableResearchReport {
    pub format: String,
    pub exported_at: i64,
    pub title: String,
    pub kind: String,
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub script_path: String,
    #[serde(default)]
    pub params: serde_json::Value,
    pub payload: serde_json::Value,
}

pub async fn export_research_run(
    State(state): State<Arc<AppState>>,
    AxumPath(run_id): AxumPath<i64>,
    Query(q): Query<ExpectedDbUuidQuery>,
) -> ApiResult<Json<PortableResearchReport>> {
    let (_p, db_arc) = state.active_db()?;
    let report = tokio::task::spawn_blocking(move || -> ApiResult<PortableResearchReport> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let current_uuid = db.db_uuid().to_string();
        ensure_expected_db_uuid(&current_uuid, q.expected_db_uuid.as_deref())?;
        let rec = db
            .get_research_run(run_id)?
            .ok_or_else(|| ApiError::not_found(format!("research run {run_id} not found")))?;
        let params = serde_json::from_str(&rec.params_json).unwrap_or_else(|_| serde_json::json!({}));
        let payload = serde_json::from_str(&rec.payload_json).unwrap_or_else(|_| serde_json::json!({}));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Ok(PortableResearchReport {
            format: PORTABLE_REPORT_FORMAT.to_string(),
            exported_at: now,
            title: rec.title,
            kind: rec.kind,
            folder: rec.folder,
            script_path: rec.script_path,
            params,
            payload,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(report))
}

#[derive(Deserialize)]
pub struct ImportResearchReportRequest {
    #[serde(default)]
    pub report: Option<PortableResearchReport>,
    #[serde(default)]
    pub json_text: Option<String>,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

pub async fn import_research_run(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ImportResearchReportRequest>,
) -> ApiResult<Json<ResearchRunDetailDto>> {
    let (_p, db_arc) = state.active_db()?;
    let mut parsed: PortableResearchReport = if let Some(r) = req.report {
        r
    } else if let Some(ref raw) = req.json_text {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ApiError::bad_request("report JSON cannot be empty"));
        }
        if trimmed.len() > 32 * 1024 * 1024 {
            return Err(ApiError::bad_request("report JSON exceeds 32 MB limit"));
        }
        if let Ok(r) = serde_json::from_str::<PortableResearchReport>(trimmed) {
            r
        } else {
            // Also accept raw ReportCanvas payload JSON directly
            let val: serde_json::Value = serde_json::from_str(trimmed)
                .map_err(|e| ApiError::bad_request(format!("invalid report JSON: {e}")))?;
            let title = val
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Imported Report")
                .to_string();
            let kind = val
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("dashboard")
                .to_string();
            PortableResearchReport {
                format: PORTABLE_REPORT_FORMAT.to_string(),
                exported_at: 0,
                title,
                kind,
                folder: String::new(),
                script_path: String::new(),
                params: serde_json::json!({}),
                payload: val,
            }
        }
    } else {
        return Err(ApiError::bad_request("provide `report` or `json_text`"));
    };

    if let Some(t) = req.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        parsed.title = t.to_string();
    }
    if parsed.title.trim().is_empty() {
        parsed.title = "Imported Report".to_string();
    }
    if parsed.kind.trim().is_empty() {
        parsed.kind = "dashboard".to_string();
    }
    let target_folder = normalize_folder_path(
        req.folder
            .as_deref()
            .unwrap_or(&parsed.folder),
    );

    let detail = tokio::task::spawn_blocking(move || -> ApiResult<ResearchRunDetailDto> {
        let params_json = serde_json::to_string(&parsed.params)?;
        let payload_json = serde_json::to_string(&parsed.payload)?;
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let current_uuid = db.db_uuid().to_string();
        let current_sig = db.db_snapshot_sig();
        let rec = db.create_research_run_in_folder(
            parsed.title.trim(),
            parsed.kind.trim(),
            parsed.script_path.trim(),
            "imported",
            &params_json,
            &payload_json,
            &target_folder,
        )?;
        Ok(to_detail(rec, &current_uuid, &current_sig))
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(detail))
}

// ============================================================================
// POST /api/research/pots-report — Native Rust «Банки, позиции и стеки» + «Быстрые фильтры (Spot Tags)»
// ============================================================================

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PotsReportRequest {
    #[serde(default)]
    pub subject: SubjectSpec,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub stack_basis: PotReportStackBasis,
    #[serde(default)]
    pub min_stack_bb: Option<f64>,
    #[serde(default)]
    pub max_stack_bb: Option<f64>,
    #[serde(default)]
    pub min_stage_x: Option<f64>,
    #[serde(default)]
    pub max_stage_x: Option<f64>,
    #[serde(default)]
    pub stack_edges_bb: Option<Vec<f64>>,
    #[serde(default)]
    pub min_pot_bb: Option<f64>,
    #[serde(default)]
    pub max_pot_bb: Option<f64>,
    #[serde(default)]
    pub pot_edges_bb: Option<Vec<f64>>,
    #[serde(default)]
    pub net_scope: NetThresholdScope,
    #[serde(default)]
    pub min_won_bb: Option<f64>,
    #[serde(default)]
    pub min_lost_bb: Option<f64>,
    #[serde(default)]
    pub min_abs_net_bb: Option<f64>,
    #[serde(default)]
    pub min_invested_bb: Option<f64>,
    #[serde(default)]
    pub max_invested_bb: Option<f64>,
    #[serde(default)]
    pub pot_types: Vec<PotTypeFilter>,
    #[serde(default)]
    pub flop_players: FlopPlayersFilter,
    #[serde(default)]
    pub allin_preflop: TriFilter,
    #[serde(default)]
    pub saw_flop: TriFilter,
    #[serde(default)]
    pub went_to_sd: TriFilter,
    #[serde(default)]
    pub vpip_only: bool,
    #[serde(default)]
    pub busted_only: bool,
    #[serde(default)]
    pub stas_tags: Vec<StasFilterTag>,
    #[serde(default)]
    pub hand_strength_street: HandStrengthStreet,
    #[serde(default)]
    pub spot_stat_spec: Option<pd_stats::PlainBuilderSpec>,
    #[serde(default)]
    pub spot_stat_match: Option<String>,
    #[serde(default)]
    pub sections: Option<PotReportSections>,
    #[serde(default)]
    pub top_hands_limit: Option<usize>,
    #[serde(default)]
    pub max_bucket_sample_hands: Option<usize>,
    /// Optional: save the computed report into `research_runs` of the active DB.
    #[serde(default)]
    pub save: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub folder: Option<String>,
    /// Optional: save the configuration as a reusable cross-DB template (`kind: "pots_report"`).
    #[serde(default)]
    pub save_preset_name: Option<String>,
    #[serde(default)]
    pub save_preset_folder: Option<String>,
    #[serde(default)]
    pub save_preset_description: Option<String>,
    /// Optional: inline initial hands page in the same `/api/research/pots-report` response.
    #[serde(default)]
    pub initial_hands_sort: Option<PotHandsSort>,
    #[serde(default)]
    pub initial_hands_limit: Option<usize>,
    #[serde(default)]
    pub initial_hands_drill: Option<PotBucketDrill>,
    #[serde(default)]
    pub client_scope: Option<String>,
}

#[derive(Serialize)]
pub struct PotsReportResponse {
    pub eval_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_run_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_preset: Option<ResearchPresetDto>,
    #[serde(default)]
    pub db_uuid: String,
    pub db_snapshot_sig: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resolved_subject_hash: String,
    pub report: PotReportResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_hands: Option<PotHandsPageResult>,
}

pub(crate) fn build_pot_report_spec(req: &PotsReportRequest) -> ApiResult<PotReportSpec> {
    let filter = build_query_filter(req.filter.as_ref())?;
    crate::dto::validate_stage_x_bounds(req.min_stage_x, req.max_stage_x)?;
    let eff_min_stage_x = match (req.min_stage_x, filter.min_stage_x) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let eff_max_stage_x = match (req.max_stage_x, filter.max_stage_x) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    crate::dto::validate_stage_x_bounds(eff_min_stage_x, eff_max_stage_x)?;
    let mut spec = PotReportSpec {
        filter,
        stack_basis: req.stack_basis,
        min_stack_bb: req.min_stack_bb,
        max_stack_bb: req.max_stack_bb,
        min_stage_x: eff_min_stage_x,
        max_stage_x: eff_max_stage_x,
        min_pot_bb: req.min_pot_bb,
        max_pot_bb: req.max_pot_bb,
        net_scope: req.net_scope,
        min_won_bb: req.min_won_bb,
        min_lost_bb: req.min_lost_bb,
        min_abs_net_bb: req.min_abs_net_bb,
        min_invested_bb: req.min_invested_bb,
        max_invested_bb: req.max_invested_bb,
        pot_types: req.pot_types.clone(),
        flop_players: req.flop_players,
        allin_preflop: req.allin_preflop,
        saw_flop: req.saw_flop,
        went_to_sd: req.went_to_sd,
        vpip_only: req.vpip_only,
        busted_only: req.busted_only,
        stas_tags: req.stas_tags.clone(),
        hand_strength_street: req.hand_strength_street,
        spot_stat_spec: req.spot_stat_spec.clone(),
        spot_stat_match: req.spot_stat_match.clone(),
        sections: req.sections.clone().unwrap_or_default(),
        top_hands_limit: req.top_hands_limit.unwrap_or(50).min(200),
        max_bucket_sample_hands: req.max_bucket_sample_hands.unwrap_or(40).min(100),
        ..PotReportSpec::default()
    };
    if let Some(ref edges) = req.stack_edges_bb {
        if !edges.is_empty() {
            spec.stack_edges_bb = edges.clone();
        }
    }
    if let Some(ref edges) = req.pot_edges_bb {
        if !edges.is_empty() {
            spec.pot_edges_bb = edges.clone();
        }
    }
    Ok(spec)
}

/// The index records one optional strength value per row. A missing value
/// means "unknown hand" only when that street was actually evaluated.
pub(crate) fn index_supports_drill(spec: &PotReportSpec, drill: Option<&PotBucketDrill>) -> bool {
    match drill {
        Some(PotBucketDrill::HandStrength { street, .. }) => {
            spec.sections.by_hand_strength && *street == spec.hand_strength_street
        }
        _ => true,
    }
}

pub(crate) fn pots_report_cache_key(
    db_path_str: &str,
    db_sig: &str,
    subject: &pd_stats::Subject,
    spec: &PotReportSpec,
) -> String {
    serde_json::to_string(&(
        db_path_str,
        db_sig,
        subject,
        &spec.filter,
        (
            spec.stack_basis,
            spec.min_stack_bb,
            spec.max_stack_bb,
            spec.min_stage_x,
            spec.max_stage_x,
            spec.min_pot_bb,
            spec.max_pot_bb,
        ),
        (
            spec.net_scope,
            spec.min_won_bb,
            spec.min_lost_bb,
            spec.min_abs_net_bb,
            spec.min_invested_bb,
            spec.max_invested_bb,
        ),
        (
            &spec.pot_types,
            spec.flop_players,
            spec.allin_preflop,
            spec.saw_flop,
            spec.went_to_sd,
            spec.vpip_only,
            spec.busted_only,
            &spec.stas_tags,
            spec.sections.by_hand_strength.then_some(spec.hand_strength_street),
            &spec.spot_stat_spec,
            &spec.spot_stat_match,
        ),
    ))
    .unwrap_or_default()
}

fn mtt_entries_cache_key(
    db_path_str: &str,
    db_sig: &str,
    subject: &pd_stats::Subject,
    filter: &pd_stats::QueryFilter,
    min_stage_x: Option<f64>,
    max_stage_x: Option<f64>,
) -> String {
    serde_json::to_string(&(db_path_str, db_sig, subject, filter, min_stage_x, max_stage_x))
        .unwrap_or_default()
}

pub async fn compute_pots_report(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PotsReportRequest>,
) -> ApiResult<Json<PotsReportResponse>> {
    compute_pots_report_impl(state, None, req).await
}

pub async fn compute_pots_report_http(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<PotsReportRequest>,
) -> ApiResult<Json<PotsReportResponse>> {
    compute_pots_report_impl(state, Some(headers), req).await
}

async fn compute_pots_report_impl(
    state: Arc<AppState>,
    headers: Option<HeaderMap>,
    mut req: PotsReportRequest,
) -> ApiResult<Json<PotsReportResponse>> {
    let client_scope = crate::handlers_popups::extract_client_scope(
        req.client_scope.take().as_deref(),
        headers.as_ref(),
    );
    let (db_path, db_arc, start_db_epoch) = state.active_db_with_epoch()?;
    let db_path_str = crate::dto::strip_windows_unc_prefix_str(&db_path.display().to_string());
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let pots_gen = client_scope
        .as_deref()
        .map(|scope| state.next_pots_report_gen_scoped(&db_path_str, scope));
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed)
        || state.active_db_epoch.load(Ordering::Acquire) != start_db_epoch
        || pots_gen
            .as_ref()
            .is_some_and(|(counter, my_gen)| counter.load(Ordering::Relaxed) != *my_gen)
    {
        drop(permit);
        drop(db_arc);
        state.evict_if_inactive(&db_path);
        return Err(ApiError::cancelled("pots report cancelled or superseded"));
    }
    let state_cl = state.clone();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<PotsReportResponse> {
        let _permit = permit;
        let eval_res = (|| -> ApiResult<PotsReportResponse> {
            let is_aborted = || {
                client_cancelled.load(Ordering::Relaxed)
                    || state_cl.active_db_epoch.load(Ordering::Acquire) != start_db_epoch
                    || pots_gen
                        .as_ref()
                        .is_some_and(|(counter, my_gen)| counter.load(Ordering::Relaxed) != *my_gen)
            };
            if is_aborted() {
                return Err(ApiError::cancelled("pots report cancelled or superseded"));
            }
            let spec = build_pot_report_spec(&req)?;

            let (report, initial_hands, db_uuid, db_sig, subject_hash, saved_report_enriched) = {
                let db = db_arc
                    .read()
                    .map_err(|_| ApiError::internal("db lock poisoned"))?;
                if is_aborted() {
                    return Err(ApiError::cancelled("pots report cancelled or superseded"));
                }
                let db_uuid = db.db_uuid().to_string();
            let db_sig = db.db_snapshot_sig();
            state_cl.update_cached_db_meta(&db_path, db.fast_live_hand_count(), Some(db_sig.clone()));
            let (subject, subject_label) = resolve_subject_global(&state_cl, &db, &req.subject)?;
            let subject_hash = compute_subject_hash(&subject);
            let mtt_key = mtt_entries_cache_key(
                &db_path_str,
                &db_sig,
                &subject,
                &spec.filter,
                spec.min_stage_x,
                spec.max_stage_x,
            );
            let cached_mtt = state_cl
                .mtt_entries_cache
                .lock()
                .ok()
                .and_then(|mut c| c.get(&mtt_key));
            let had_cached_mtt = cached_mtt.is_some();

            let (mut report, opt_index) = compute_pot_report_with_index_cancellable(
                &db,
                &subject,
                &subject_label,
                &spec,
                cached_mtt,
                &is_aborted,
            )?;

            if !had_cached_mtt {
                if let Ok(mut mc) = state_cl.mtt_entries_cache.lock() {
                    mc.insert(mtt_key, report.mtt_entries.clone());
                }
            }

            if let Some(ref mut mtt) = report.mtt_entries {
                for row in mtt.tournaments.iter_mut().take(200) {
                    if row.title.is_none() && row.first_hand_uid != 0 {
                        if let Ok(Some(raw)) = db.get_raw_hand_by_uid(row.first_hand_uid) {
                            row.title = pd_parsers::tournament_meta::extract_tournament_title_from_raw(
                                pd_model::Room::from_u8(row.room_id),
                                &raw,
                            );
                        }
                    }
                }
            }

            let arc_idx = opt_index.map(Arc::new);
            if let Some(ref idx) = arc_idx {
                if state_cl.active_db_epoch.load(Ordering::Acquire) == start_db_epoch {
                    let pots_key = pots_report_cache_key(&db_path_str, &db_sig, &subject, &spec);
                    if let Ok(mut pc) = state_cl.pots_report_index_cache.lock() {
                        pc.insert(pots_key, Arc::clone(idx));
                    }
                }
            }

            let init_hands = if let Some(limit) = req.initial_hands_limit.filter(|&l| l > 0) {
                let sort = req.initial_hands_sort.unwrap_or_default();
                let drill = req.initial_hands_drill.as_ref();
                let usable = arc_idx.as_ref().filter(|_| index_supports_drill(&spec, drill));
                Some(if let Some(idx) = usable {
                    query_cached_pot_hands(&db, idx, drill, sort, 0, limit)?
                } else {
                    query_pot_report_hands_cancellable(
                        &db,
                        &subject,
                        &spec,
                        drill,
                        sort,
                        0,
                        limit,
                        &is_aborted,
                    )?
                })
            } else {
                None
            };

            let saved_report_enriched = if req.save
                && report.top_won.is_empty()
                && report.top_lost.is_empty()
                && report.largest_pots.is_empty()
            {
                arc_idx.as_ref().map(|idx| {
                    let mut cloned = report.clone();
                    enrich_pot_report_top_hands_from_idx(&db, idx, &mut cloned);
                    cloned
                })
            } else {
                None
            };

            (report, init_hands, db_uuid, db_sig, subject_hash, saved_report_enriched)
        };

        let eval_ms = report.eval_ms;
        let report_title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Банки и позиции · {}", report.subject_label));

        if req.save && state_cl.active_db_epoch.load(Ordering::Acquire) != start_db_epoch {
            return Err(ApiError::cancelled("active database switched before save"));
        }
        let saved_run_id = if req.save {
            let report_for_save = saved_report_enriched.as_ref().unwrap_or(&report);
            let dashboard = pot_report_to_dashboard_json(&report_title, report_for_save);
            let mut params_val = serde_json::to_value(&req)?;
            if let Some(obj) = params_val.as_object_mut() {
                if !db_uuid.is_empty() {
                    obj.insert(
                        "db_uuid".to_string(),
                        serde_json::Value::String(db_uuid.clone()),
                    );
                }
                obj.insert(
                    "db_snapshot_sig".to_string(),
                    serde_json::Value::String(db_sig.clone()),
                );
                obj.insert(
                    "resolved_subject_hash".to_string(),
                    serde_json::Value::String(subject_hash.clone()),
                );
            }
            let params_json = serde_json::to_string(&params_val)?;
            let payload_json = serde_json::to_string(&dashboard)?;
            let target_folder = normalize_folder_path(req.folder.as_deref().unwrap_or(""));
            let db = db_arc
                .read()
                .map_err(|_| ApiError::internal("db lock poisoned"))?;
            let rec = db.create_research_run_in_folder(
                &report_title,
                "pots_report",
                "",
                "native_rust",
                &params_json,
                &payload_json,
                &target_folder,
            )?;
            Some(rec.run_id)
        } else {
            None
        };

        let saved_preset = if let Some(preset_name) = req
            .save_preset_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let preset_folder = normalize_folder_path(
                req.save_preset_folder
                    .as_deref()
                    .or(req.folder.as_deref())
                    .unwrap_or(""),
            );
            let desc = req
                .save_preset_description
                .as_deref()
                .unwrap_or("")
                .trim();
            let config_val = serde_json::json!({
                "filter": req.filter,
                "stack_basis": req.stack_basis,
                "min_stack_bb": req.min_stack_bb,
                "max_stack_bb": req.max_stack_bb,
                "min_stage_x": req.min_stage_x.or_else(|| spec.min_stage_x),
                "max_stage_x": req.max_stage_x.or_else(|| spec.max_stage_x),
                "mystery_bounty_phase": req.filter.as_ref().and_then(|f| f.mystery_bounty_phase.clone()),
                "stack_edges_bb": report.stack_edges_bb,
                "min_pot_bb": req.min_pot_bb,
                "max_pot_bb": req.max_pot_bb,
                "pot_edges_bb": report.pot_edges_bb,
                "net_scope": req.net_scope,
                "min_won_bb": req.min_won_bb,
                "min_lost_bb": req.min_lost_bb,
                "min_abs_net_bb": req.min_abs_net_bb,
                "min_invested_bb": req.min_invested_bb,
                "max_invested_bb": req.max_invested_bb,
                "pot_types": req.pot_types,
                "flop_players": req.flop_players,
                "allin_preflop": req.allin_preflop,
                "saw_flop": req.saw_flop,
                "went_to_sd": req.went_to_sd,
                "vpip_only": req.vpip_only,
                "busted_only": req.busted_only,
                "stas_tags": req.stas_tags,
                "hand_strength_street": req.hand_strength_street,
                "spot_stat_spec": req.spot_stat_spec,
                "spot_stat_match": req.spot_stat_match,
                "sections": spec.sections,
                "top_hands_limit": spec.top_hands_limit,
            });
            let params_json = serde_json::to_string(&config_val)?;
            let mut cfg = state_cl
                .global_config
                .lock()
                .map_err(|_| ApiError::internal("global config lock poisoned"))?;
            let rec = cfg.upsert_script_preset_in_folder(
                preset_name,
                "pots_report",
                "",
                &params_json,
                desc,
                &preset_folder,
            )?;
            let trusted_hashes = load_trusted_script_hashes(&cfg);
            Some(preset_record_to_dto(rec, &trusted_hashes))
        } else {
            None
        };

            if state_cl.active_db_epoch.load(Ordering::Acquire) != start_db_epoch {
                return Err(ApiError::cancelled("active database switched"));
            }

            Ok(PotsReportResponse {
                eval_ms,
                saved_run_id,
                saved_preset,
                db_uuid,
                db_snapshot_sig: db_sig,
                resolved_subject_hash: subject_hash,
                report,
                initial_hands,
            })
        })();
        drop(db_arc);
        state_cl.evict_if_inactive(&db_path);
        eval_res
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Clone, Debug, Deserialize)]
pub struct PotsReportHandsRequest {
    #[serde(flatten)]
    pub report_req: PotsReportRequest,
    #[serde(default)]
    pub drill: Option<PotBucketDrill>,
    #[serde(default)]
    pub sort: PotHandsSort,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_pots_hands_limit")]
    pub limit: usize,
}

fn default_pots_hands_limit() -> usize {
    100
}

fn default_pots_hand_uids_limit() -> usize {
    50_000
}

#[derive(Clone, Debug, Deserialize)]
pub struct PotsReportHandUidsRequest {
    #[serde(flatten)]
    pub report_req: PotsReportRequest,
    #[serde(default)]
    pub drill: Option<PotBucketDrill>,
    #[serde(default)]
    pub sort: PotHandsSort,
    #[serde(default = "default_pots_hand_uids_limit")]
    pub limit: usize,
    #[serde(default = "default_true")]
    pub only_with_hole_cards: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct PotsReportHandUidsResponse {
    pub eval_ms: f64,
    pub total_count: u64,
    pub hand_uids: Vec<u64>,
}

pub async fn query_pots_report_hands(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PotsReportHandsRequest>,
) -> ApiResult<Json<PotHandsPageResult>> {
    let (db_path, db_arc) = state.active_db()?;
    let db_path_str = crate::dto::strip_windows_unc_prefix_str(&db_path.display().to_string());
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("pots report hands query cancelled by client"));
    }
    let state_cl = state.clone();

    let page = tokio::task::spawn_blocking(move || -> ApiResult<PotHandsPageResult> {
        let _permit = permit;
        let is_aborted = || client_cancelled.load(Ordering::Relaxed);
        if is_aborted() {
            return Err(ApiError::cancelled("pots report hands query cancelled by client"));
        }
        let r = &req.report_req;
        let spec = build_pot_report_spec(r)?;
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let db_sig = db.db_snapshot_sig();
        state_cl.update_cached_db_meta(&db_path, db.fast_live_hand_count(), Some(db_sig.clone()));
        let (subject, _label) = resolve_subject_global(&state_cl, &db, &r.subject)?;
        let pots_key = pots_report_cache_key(&db_path_str, &db_sig, &subject, &spec);
        let cached_idx = if index_supports_drill(&spec, req.drill.as_ref()) {
            state_cl
                .pots_report_index_cache
                .lock()
                .ok()
                .and_then(|mut c| c.get(&pots_key))
        } else {
            None
        };
        if let Some(idx) = cached_idx {
            return Ok(query_cached_pot_hands(
                &db,
                &idx,
                req.drill.as_ref(),
                req.sort,
                req.offset,
                req.limit,
            )?);
        }
        Ok(query_pot_report_hands_cancellable(
            &db,
            &subject,
            &spec,
            req.drill.as_ref(),
            req.sort,
            req.offset,
            req.limit,
            &is_aborted,
        )?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(page))
}

pub async fn query_pots_report_hand_uids(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PotsReportHandUidsRequest>,
) -> ApiResult<Json<PotsReportHandUidsResponse>> {
    let t0 = Instant::now();
    let (db_path, db_arc) = state.active_db()?;
    let db_path_str = crate::dto::strip_windows_unc_prefix_str(&db_path.display().to_string());
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("pots report hand uids query cancelled by client"));
    }
    let state_cl = state.clone();

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<PotsReportHandUidsResponse> {
        let _permit = permit;
        let is_aborted = || client_cancelled.load(Ordering::Relaxed);
        if is_aborted() {
            return Err(ApiError::cancelled("pots report hand uids query cancelled by client"));
        }
        let r = &req.report_req;
        let spec = build_pot_report_spec(r)?;
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let db_sig = db.db_snapshot_sig();
        state_cl.update_cached_db_meta(&db_path, db.fast_live_hand_count(), Some(db_sig.clone()));
        let (subject, _label) = resolve_subject_global(&state_cl, &db, &r.subject)?;
        let pots_key = pots_report_cache_key(&db_path_str, &db_sig, &subject, &spec);
        let cached_idx = if index_supports_drill(&spec, req.drill.as_ref()) {
            state_cl
                .pots_report_index_cache
                .lock()
                .ok()
                .and_then(|mut c| c.get(&pots_key))
        } else {
            None
        };
        let (hand_uids, total_count) = if let Some(idx) = cached_idx {
            query_cached_pot_hand_uids(
                &idx,
                req.drill.as_ref(),
                req.sort,
                req.limit,
                req.only_with_hole_cards,
            )
        } else {
            query_pot_report_hand_uids_cancellable(
                &db,
                &subject,
                &spec,
                req.drill.as_ref(),
                req.sort,
                req.limit,
                req.only_with_hole_cards,
                &is_aborted,
            )?
        };
        let eval_ms = (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
        Ok(PotsReportHandUidsResponse {
            eval_ms,
            total_count,
            hand_uids,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Clone, Debug, Deserialize)]
pub struct PotsReportTournamentHandsRequest {
    #[serde(default)]
    pub subject: SubjectSpec,
    pub room_id: u8,
    pub tournament_hash: String,
    #[serde(default)]
    pub player_id: Option<u64>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub tail: bool,
}

#[derive(Serialize)]
pub struct PotsReportTournamentHandsResponse {
    pub eval_ms: f64,
    pub total: usize,
    pub hands: Vec<pd_stats::PotTopHand>,
}

pub async fn query_pots_report_tournament_hands(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PotsReportTournamentHandsRequest>,
) -> ApiResult<Json<PotsReportTournamentHandsResponse>> {
    let t0 = Instant::now();
    let th_u64: u64 = req
        .tournament_hash
        .trim()
        .parse()
        .map_err(|_| ApiError::bad_request("invalid tournament_hash"))?;
    let limit = req.limit.unwrap_or(2_000).clamp(1, 5_000);
    let (_db_path, db_arc) = state.active_db()?;
    let state_cl = state.clone();

    let hands = tokio::task::spawn_blocking(move || -> ApiResult<Vec<pd_stats::PotTopHand>> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let (subject, _label) = resolve_subject_global(&state_cl, &db, &req.subject)?;
        let effective_subject = if let Some(pid) = req.player_id {
            if pid == 0 {
                return Err(ApiError::bad_request("invalid player_id"));
            }
            match subject {
                pd_stats::Subject::Alias { name, members } => {
                    let filtered: Vec<_> = members
                        .into_iter()
                        .filter(|m| m.player_id == pid)
                        .collect();
                    if filtered.is_empty() {
                        pd_stats::Subject::player(pid)
                    } else {
                        pd_stats::Subject::alias(name, filtered)
                    }
                }
                _ => pd_stats::Subject::player(pid),
            }
        } else {
            subject
        };
        Ok(pd_stats::collect_tournament_hands_with_tail(
            &db,
            &effective_subject,
            req.room_id,
            th_u64,
            limit,
            req.tail,
        )?)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    let total = hands.len();
    let eval_ms = (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
    Ok(Json(PotsReportTournamentHandsResponse {
        eval_ms,
        total,
        hands,
    }))
}

#[cfg(test)]
mod tests {
    use super::resolve_script_timeout_secs;

    #[cfg(unix)]
    #[test]
    fn python3_is_used_only_if_the_first_executable_is_missing() {
        use std::io::{Error, ErrorKind};
        let mut names = Vec::new();
        let value = super::launch_python(|exe| {
            names.push(exe.to_owned());
            match exe {
                "python" => Err(Error::from(ErrorKind::NotFound)),
                "python3" => Ok(42),
                _ => unreachable!(),
            }
        });
        assert_eq!(value.unwrap(), 42);
        assert_eq!(names, ["python", "python3"]);

        for result in [Ok(true), Ok(false), Err(ErrorKind::PermissionDenied)] {
            let mut calls = 0;
            let outcome = super::launch_python(|_| {
                calls += 1;
                result.map_err(Error::from)
            });
            assert_eq!(outcome.map_err(|e| e.kind()), result);
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn resolve_script_timeout_secs_uses_hour_default_and_four_hour_cap() {
        assert_eq!(resolve_script_timeout_secs(None), 3600);
        assert_eq!(resolve_script_timeout_secs(Some(0)), 1);
        assert_eq!(resolve_script_timeout_secs(Some(900)), 900);
        assert_eq!(resolve_script_timeout_secs(Some(99_999)), 14_400);
    }

    #[test]
    fn v5078_k31_ingest_staged_runs_handles_many_files_and_filters_execution_id() {
        let dir = std::env::temp_dir().join(format!("pd_v5078_k31_{}.pddb", std::process::id()));
        let stage = std::env::temp_dir().join(format!("pd_v5078_stage_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&stage);
        std::fs::create_dir_all(&stage).unwrap();
        let db = pd_storage::Database::open_or_create(&dir).unwrap();
        let _other = db
            .create_research_run("concurrent_other", "script", "other.py", "", "{}", "{}")
            .unwrap();
        std::fs::write(
            stage.join("0000_foreign.json"),
            r#"{"execution_id":"wrong_exec","title":"Foreign","kind":"script","folder":"","params":{},"payload":{}}"#,
        )
        .unwrap();
        for i in 1..=65 {
            let body = serde_json::json!({
                "execution_id": "exec_target_1",
                "title": format!("run_{i:03}"),
                "kind": "script",
                "script_path": "bulk.py",
                "script_hash": "h",
                "folder": "",
                "params": {},
                "payload": {},
            });
            std::fs::write(
                stage.join(format!("run_{i:03}.json")),
                body.to_string(),
            )
            .unwrap();
        }
        let got = super::ingest_staged_research_runs(
            &db,
            &stage,
            "exec_target_1",
            Some("BatchFolder"),
        )
        .unwrap();
        assert_eq!(got.len(), 65, "all 65 matching staged runs must be ingested");
        assert!(got.iter().all(|r| r.folder == "BatchFolder"));
        assert!(got.iter().all(|r| r.db_uuid.as_deref() == Some(db.db_uuid())));
        assert!(got.iter().all(|r| !r.title.contains("Foreign")));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&stage);
    }
}
